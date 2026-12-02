; Loom Task Manager Windows Installer (NSIS 3.x / MUI2 Unicode)
;
; Required /D defines (passed by packaging/windows/package-release.ps1):
;   VERSION      - Semantic version string (e.g. 0.1.0 or 0.1.0-rc.1)
;   VI_VERSION   - Four-part numeric version for PE VersionInfo (e.g. 0.1.0.0)
;   ARCH         - Target architecture: x64, arm64, or x86
;   BINARY_PATH  - Path to loom-app.exe
;   ICON_PATH    - Path to assets/loom.ico
;   LICENSE_PATH - Path to LICENSE
;   OUTPUT_PATH  - Output setup executable path
;
; Optional silent-upgrade CLI flags:
;   /S           - Silent install (skips MUI pages)
;   /AUTOSTART   - When combined with /S, relaunches Loom via explorer.exe (standard user token)
;                  after installation completes (in-place upgrades preserve IFEO & admin hooks).

Unicode True
ManifestDPIAware true
SetCompressor /SOLID lzma

!ifndef VERSION
  !error "VERSION must be defined (e.g. /DVERSION=0.1.0)"
!endif
!ifndef VI_VERSION
  !error "VI_VERSION must be defined (e.g. /DVI_VERSION=0.1.0.0)"
!endif
!ifndef ARCH
  !define ARCH "x64"
!endif
!ifndef BINARY_PATH
  !define BINARY_PATH "..\..\..\target\release\loom-app.exe"
!endif
!ifndef ICON_PATH
  !define ICON_PATH "..\..\..\assets\loom.ico"
!endif
!ifndef LICENSE_PATH
  !define LICENSE_PATH "..\..\..\LICENSE"
!endif
!ifndef OUTPUT_PATH
  !define OUTPUT_PATH "..\..\..\dist\loom-${VERSION}-windows-${ARCH}-setup.exe"
!endif

!define APP_NAME "Loom Task Manager"
!define APP_EXE "loom-app.exe"
!define APP_PUBLISHER "Loom Contributors"
!define APP_URL "https://github.com/wangdiandao/Loom"
!define REG_APP_KEY "Software\Loom\TaskManager"
!define REG_UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\LoomTaskManager"

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"

Name "${APP_NAME} ${VERSION}"
OutFile "${OUTPUT_PATH}"
BrandingText "${APP_NAME} ${VERSION}"

; Per-machine Program Files installation is required so Windows ACL verification
; (`install_guard`) permits opt-in Task Manager replacement and persistent admin startup.
RequestExecutionLevel admin

!if "${ARCH}" == "x86"
  InstallDir "$PROGRAMFILES\Loom"
!else
  InstallDir "$PROGRAMFILES64\Loom"
!endif
InstallDirRegKey HKLM "${REG_APP_KEY}" "InstallDir"

; Modern UI configuration
!define MUI_ABORTWARNING
!define MUI_ICON "${ICON_PATH}"
!define MUI_UNICON "${ICON_PATH}"
!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_FUNCTION "LaunchLoomStandard"

; Installer pages
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "${LICENSE_PATH}"
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

; Uninstaller pages
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

; Supported installer languages (matching Loom's bilingual UI)
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "SimpChinese"

; Installer PE VersionInfo metadata (must follow MUI_LANGUAGE macros)
VIProductVersion "${VI_VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductName" "${APP_NAME}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "CompanyName" "${APP_PUBLISHER}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileDescription" "${APP_NAME} Setup"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileVersion" "${VI_VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "LegalCopyright" "Copyright (c) ${APP_PUBLISHER} (Apache-2.0)"

; Localized strings
LangString SEC_CORE_NAME ${LANG_ENGLISH} "Loom Task Manager (required)"
LangString SEC_CORE_NAME ${LANG_SIMPCHINESE} "Loom 任务管理器（必需）"
LangString SEC_CORE_DESC ${LANG_ENGLISH} "Install the Loom Task Manager application and uninstaller."
LangString SEC_CORE_DESC ${LANG_SIMPCHINESE} "安装 Loom 任务管理器主程序与卸载程序。"

LangString SEC_STARTMENU_NAME ${LANG_ENGLISH} "Start Menu Shortcut"
LangString SEC_STARTMENU_NAME ${LANG_SIMPCHINESE} "开始菜单快捷方式"
LangString SEC_STARTMENU_DESC ${LANG_ENGLISH} "Create a Start Menu shortcut for Loom Task Manager."
LangString SEC_STARTMENU_DESC ${LANG_SIMPCHINESE} "在开始菜单中创建 Loom 任务管理器快捷方式。"

LangString SEC_DESKTOP_NAME ${LANG_ENGLISH} "Desktop Shortcut"
LangString SEC_DESKTOP_NAME ${LANG_SIMPCHINESE} "桌面快捷方式"
LangString SEC_DESKTOP_DESC ${LANG_ENGLISH} "Create a Desktop shortcut for Loom Task Manager."
LangString SEC_DESKTOP_DESC ${LANG_SIMPCHINESE} "在桌面创建 Loom 任务管理器快捷方式。"

LangString ERR_REQUIRES_X64 ${LANG_ENGLISH} "This installer requires 64-bit Windows."
LangString ERR_REQUIRES_X64 ${LANG_SIMPCHINESE} "此安装程序需要 64 位 Windows 系统。"

Function .onInit
!if "${ARCH}" != "x86"
  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "$(ERR_REQUIRES_X64)"
    Abort
  ${EndIf}
  SetRegView 64
  SetShellVarContext all

  ; Preserve previous 64-bit install path on in-place upgrades unless /D= overrode $INSTDIR.
  ${If} $INSTDIR == "$PROGRAMFILES64\Loom"
    ReadRegStr $2 HKLM "${REG_APP_KEY}" "InstallDir"
    ${If} $2 != ""
      StrCpy $INSTDIR $2
    ${EndIf}
  ${EndIf}
!else
  SetRegView 32
  SetShellVarContext all
!endif
FunctionEnd

Function un.onInit
!if "${ARCH}" != "x86"
  SetRegView 64
!else
  SetRegView 32
!endif
  SetShellVarContext all
FunctionEnd

; Launch Loom via explorer.exe so it starts under the interactive user's standard token.
; If persistent administrator startup is configured, loom-app.exe routes via loom_pal::admin::route.
Function LaunchLoomStandard
  Exec '"$WINDIR\explorer.exe" "$INSTDIR\${APP_EXE}"'
FunctionEnd

; In silent mode (/S), MUI_PAGE_FINISH is skipped; handle /AUTOSTART relaunch here.
Function .onInstSuccess
  ${If} ${Silent}
    Push $R0
    Push $R1
    ${GetParameters} $R0
    ClearErrors
    ${GetOptions} $R0 "/AUTOSTART" $R1
    ${IfNot} ${Errors}
      Call LaunchLoomStandard
    ${EndIf}
    Pop $R1
    Pop $R0
  ${EndIf}
FunctionEnd

Section "$(SEC_CORE_NAME)" SecCore
  SectionIn RO
  SetShellVarContext all
  SetOutPath "$INSTDIR"

  ; If upgrading over a running Loom instance, wait briefly (~3 s) for graceful exit
  ; (e.g. when triggered via /S /AUTOSTART) before falling back to taskkill /F.
  ${If} ${FileExists} "$INSTDIR\${APP_EXE}"
    StrCpy $1 0
    ${Do}
      ClearErrors
      FileOpen $0 "$INSTDIR\${APP_EXE}" a
      ${IfNot} ${Errors}
        FileClose $0
        ${ExitDo}
      ${EndIf}
      IntOp $1 $1 + 1
      ${If} $1 >= 15
        nsExec::ExecToLog 'taskkill /F /IM ${APP_EXE}'
        Pop $0
        Sleep 500
        ${ExitDo}
      ${EndIf}
      Sleep 200
    ${Loop}
  ${EndIf}

  File "/oname=${APP_EXE}" "${BINARY_PATH}"
  File "/oname=LICENSE" "${LICENSE_PATH}"
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  ; Compute installed size in KiB for Windows Apps & Features.
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0

  ; Application install metadata
  WriteRegStr HKLM "${REG_APP_KEY}" "InstallDir" "$INSTDIR"
  WriteRegStr HKLM "${REG_APP_KEY}" "Version" "${VERSION}"
  WriteRegStr HKLM "${REG_APP_KEY}" "Arch" "${ARCH}"

  ; Windows Add/Remove Programs metadata
  WriteRegStr HKLM "${REG_UNINSTALL_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKLM "${REG_UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "${REG_UNINSTALL_KEY}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKLM "${REG_UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKLM "${REG_UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "${REG_UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKLM "${REG_UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegStr HKLM "${REG_UNINSTALL_KEY}" "URLInfoAbout" "${APP_URL}"
  WriteRegDWORD HKLM "${REG_UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKLM "${REG_UNINSTALL_KEY}" "NoRepair" 1
  WriteRegDWORD HKLM "${REG_UNINSTALL_KEY}" "EstimatedSize" "$0"
SectionEnd

Section "$(SEC_STARTMENU_NAME)" SecStartMenu
  SetShellVarContext all
  CreateDirectory "$SMPROGRAMS\Loom"
  CreateShortCut "$SMPROGRAMS\Loom\${APP_NAME}.lnk" \
    "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0 SW_SHOWNORMAL "" "${APP_NAME}"
SectionEnd

Section /o "$(SEC_DESKTOP_NAME)" SecDesktop
  SetShellVarContext all
  CreateShortCut "$DESKTOP\${APP_NAME}.lnk" \
    "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0 SW_SHOWNORMAL "" "${APP_NAME}"
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${SecCore} "$(SEC_CORE_DESC)"
  !insertmacro MUI_DESCRIPTION_TEXT ${SecStartMenu} "$(SEC_STARTMENU_DESC)"
  !insertmacro MUI_DESCRIPTION_TEXT ${SecDesktop} "$(SEC_DESKTOP_DESC)"
!insertmacro MUI_FUNCTION_DESCRIPTION_END

Section "Uninstall"
  SetShellVarContext all

  ; Clean up opt-in IFEO Task Manager replacement and persistent admin Task Scheduler entries
  ; before deleting loom-app.exe.
  ${If} ${FileExists} "$INSTDIR\${APP_EXE}"
    nsExec::ExecToLog '"$INSTDIR\${APP_EXE}" --loom-taskmgr-uninstall'
    Pop $0
    nsExec::ExecToLog '"$INSTDIR\${APP_EXE}" --loom-admin-uninstall'
    Pop $0

    ; Stop any running instance so file deletion succeeds cleanly.
    ClearErrors
    FileOpen $0 "$INSTDIR\${APP_EXE}" a
    ${If} ${Errors}
      nsExec::ExecToLog 'taskkill /F /IM ${APP_EXE}'
      Pop $0
      Sleep 500
    ${Else}
      FileClose $0
    ${EndIf}
  ${EndIf}

  Delete "$SMPROGRAMS\Loom\${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\Loom"
  Delete "$DESKTOP\${APP_NAME}.lnk"

  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  DeleteRegKey HKLM "${REG_UNINSTALL_KEY}"
  DeleteRegKey HKLM "${REG_APP_KEY}"
  DeleteRegKey /ifempty HKLM "Software\Loom"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Loom"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run" "Loom"
SectionEnd
