; HWDash NSIS 安装脚本（perMachine）
; 构建：makensis /DSTAGE=<staging目录> HWDash.nsi
; staging 需含 HWDash.exe（Rust 单 exe，PawnIO 模块已嵌入）与
; THIRD-PARTY-LICENSES.txt 单文件第三方声明（PawnIO LGPL / Digital-7 / PresentMon MIT，
; 构建时由 scripts/merge-licenses.ps1 从 resources 源文件合并，随包分发）。
; PawnIO 官方安装器已嵌入 HWDash.exe，运行时驱动缺失自动静默安装。
; 覆盖升级不触碰三份 JSON 配置，并清理旧版 sidecar/PresentMon 残留。

Unicode True
RequestExecutionLevel admin
SetCompressor /SOLID lzma

!ifndef STAGE
  !define STAGE "..\dist-native"
!endif
!ifndef VERSION
  !define VERSION "0.7.5"
!endif

Name "HWDash"
OutFile "HWDash_${VERSION}_x64-setup.exe"
InstallDir "$PROGRAMFILES64\HWDash"
InstallDirRegKey HKLM "Software\HWDash" "InstallDir"
VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "HWDash"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "CompanyName" "0xSynt4x"
VIAddVersionKey "FileDescription" "HWDash Setup"
VIAddVersionKey "LegalCopyright" "0xSynt4x"

!include "MUI2.nsh"
!include "LogicLib.nsh"
!define MUI_ICON "..\icon.ico"
!define MUI_UNICON "..\icon.ico"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

Section "Install"
  SetShellVarContext all
  SetOutPath "$INSTDIR"
  ; 升级前结束旧进程，避免 exe 被占用（配置已由应用节流落盘）；
  ; sidecar/PresentMon 为 0.6.0 前旧版残留进程，一并结束以便清理文件
  nsExec::ExecToLog 'taskkill /IM HWDash.exe /F'
  nsExec::ExecToLog 'taskkill /IM hwdash-native.exe /F'
  nsExec::ExecToLog 'taskkill /IM hwdash-sidecar.exe /F'
  nsExec::ExecToLog 'taskkill /IM PresentMon64.exe /F'
  Sleep 500
  ; 清理旧版（sidecar + PresentMon 架构）升级残留，单 exe 版不再需要
  Delete "$INSTDIR\hwdash-sidecar.exe"
  Delete "$INSTDIR\PresentMon64.exe"
  Delete "$INSTDIR\PresentMon-LICENSE.txt"
  Delete "$INSTDIR\PresentMon-THIRD-PARTY.txt"
  File "${STAGE}\HWDash.exe"
  ; 第三方声明单文件 THIRD-PARTY-LICENSES.txt（旧版 pawnio/fonts/presentmon 三目录
  ; 及 licenses\ 目录一并清理）
  Delete "$INSTDIR\pawnio\NOTICE.md"
  Delete "$INSTDIR\pawnio\COPYING"
  Delete "$INSTDIR\pawnio\PawnIO_setup.exe"
  RMDir "$INSTDIR\pawnio"
  Delete "$INSTDIR\fonts\NOTICE.md"
  Delete "$INSTDIR\fonts\Digital-7-readme.txt"
  RMDir "$INSTDIR\fonts"
  Delete "$INSTDIR\presentmon\NOTICE.md"
  Delete "$INSTDIR\presentmon\LICENSE.txt"
  RMDir "$INSTDIR\presentmon"
  Delete "$INSTDIR\licenses\pawnio-NOTICE.md"
  Delete "$INSTDIR\licenses\pawnio-COPYING"
  Delete "$INSTDIR\licenses\digital7-NOTICE.md"
  Delete "$INSTDIR\licenses\Digital-7-readme.txt"
  Delete "$INSTDIR\licenses\presentmon-NOTICE.md"
  Delete "$INSTDIR\licenses\presentmon-LICENSE.txt"
  RMDir "$INSTDIR\licenses"
  File "${STAGE}\THIRD-PARTY-LICENSES.txt"
  ; config\ 下三份 JSON 不安装、不覆盖：原目录覆盖升级直接读回旧配置
  ; （旧版散在 exe 同目录的 JSON 由应用首次启动自动迁移进 config\）
  ; PawnIO 驱动由 HWDash.exe 设置开关打开时静默安装（安装器已嵌入）
  WriteRegStr HKLM "Software\HWDash" "InstallDir" "$INSTDIR"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\HWDash" "DisplayName" "HWDash"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\HWDash" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\HWDash" "Publisher" "0xSynt4x"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\HWDash" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\HWDash" "UninstallString" "$\"$INSTDIR\uninstall.exe$\""
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\HWDash" "NoModify" 1
  WriteRegDWORD HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\HWDash" "NoRepair" 1
  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateShortcut "$DESKTOP\HWDash.lnk" "$INSTDIR\HWDash.exe"
  CreateDirectory "$SMPROGRAMS\HWDash"
  CreateShortcut "$SMPROGRAMS\HWDash\HWDash.lnk" "$INSTDIR\HWDash.exe"
  CreateShortcut "$SMPROGRAMS\HWDash\Uninstall.lnk" "$INSTDIR\uninstall.exe"
SectionEnd

Section "Uninstall"
  SetShellVarContext all
  nsExec::ExecToLog 'taskkill /IM HWDash.exe /F'
  nsExec::ExecToLog 'taskkill /IM hwdash-native.exe /F'
  ; 旧版残留进程（若从未覆盖升级清理过）
  nsExec::ExecToLog 'taskkill /IM hwdash-sidecar.exe /F'
  nsExec::ExecToLog 'taskkill /IM PresentMon64.exe /F'
  Sleep 500
  Delete "$INSTDIR\HWDash.exe"
  Delete "$INSTDIR\THIRD-PARTY-LICENSES.txt"
  ; 旧版 licenses\ 目录兜底清理（覆盖升级时已清理）
  Delete "$INSTDIR\licenses\pawnio-NOTICE.md"
  Delete "$INSTDIR\licenses\pawnio-COPYING"
  Delete "$INSTDIR\licenses\digital7-NOTICE.md"
  Delete "$INSTDIR\licenses\Digital-7-readme.txt"
  Delete "$INSTDIR\licenses\presentmon-NOTICE.md"
  Delete "$INSTDIR\licenses\presentmon-LICENSE.txt"
  RMDir "$INSTDIR\licenses"
  ; 旧版三声明目录兜底清理（覆盖升级时已清理）
  Delete "$INSTDIR\pawnio\NOTICE.md"
  Delete "$INSTDIR\pawnio\COPYING"
  Delete "$INSTDIR\pawnio\PawnIO_setup.exe"
  RMDir "$INSTDIR\pawnio"
  Delete "$INSTDIR\fonts\NOTICE.md"
  Delete "$INSTDIR\fonts\Digital-7-readme.txt"
  RMDir "$INSTDIR\fonts"
  Delete "$INSTDIR\presentmon\NOTICE.md"
  Delete "$INSTDIR\presentmon\LICENSE.txt"
  RMDir "$INSTDIR\presentmon"
  ; 不卸载 PawnIO 驱动：共享组件，其他工具可能在用
  ; 旧版残留文件（正常覆盖升级时已清理，此处兜底）
  Delete "$INSTDIR\hwdash-sidecar.exe"
  Delete "$INSTDIR\PresentMon64.exe"
  Delete "$INSTDIR\PresentMon-LICENSE.txt"
  Delete "$INSTDIR\PresentMon-THIRD-PARTY.txt"
  Delete "$INSTDIR\uninstall.exe"
  Delete "$DESKTOP\HWDash.lnk"
  Delete "$SMPROGRAMS\HWDash\HWDash.lnk"
  Delete "$SMPROGRAMS\HWDash\Uninstall.lnk"
  RMDir "$SMPROGRAMS\HWDash"
  MessageBox MB_YESNO "是否保留配置文件（config 目录）？$\n选「否」将一并删除。" IDYES keep_config
  Delete "$INSTDIR\config\settings.json"
  Delete "$INSTDIR\config\window-state.json"
  Delete "$INSTDIR\config\widget-window-state.json"
  Delete "$INSTDIR\config\settings.json.bak"
  Delete "$INSTDIR\config\widget-window-state.json.bak"
  RMDir "$INSTDIR\config"
  ; 旧版散在 exe 同目录的 JSON 一并清
  Delete "$INSTDIR\settings.json"
  Delete "$INSTDIR\window-state.json"
  Delete "$INSTDIR\widget-window-state.json"
  Delete "$INSTDIR\settings.json.bak"
  Delete "$INSTDIR\widget-window-state.json.bak"
  keep_config:
  RMDir "$INSTDIR"
  DeleteRegKey HKLM "Software\Microsoft\Windows\CurrentVersion\Uninstall\HWDash"
  DeleteRegKey HKLM "Software\HWDash"
SectionEnd
