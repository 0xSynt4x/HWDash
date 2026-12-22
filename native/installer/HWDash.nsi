; HWDash NSIS 安装脚本（perMachine）
; 构建：makensis /DSTAGE=<staging目录> HWDash.nsi
; staging 需含 HWDash.exe（Rust 单 exe，PawnIO 模块已嵌入）、
; pawnio\NOTICE.md、pawnio\COPYING（LGPL 随包分发）及 pawnio\PawnIO_setup.exe
; （PawnIO 官方安装器未修改版，由 scripts/fetch-pawnio.ps1 下载并校验哈希）。
; 覆盖升级不触碰三份 JSON 配置，并清理旧版 sidecar/PresentMon 残留。

Unicode True
RequestExecutionLevel admin
SetCompressor /SOLID lzma

!ifndef STAGE
  !define STAGE "..\dist-native"
!endif
!ifndef VERSION
  !define VERSION "0.6.1"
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
  SetOutPath "$INSTDIR\pawnio"
  File "${STAGE}\pawnio\NOTICE.md"
  File "${STAGE}\pawnio\COPYING"
  File "${STAGE}\pawnio\PawnIO_setup.exe"
  SetOutPath "$INSTDIR"
  ; settings.json / window-state.json / widget-window-state.json 不安装、不覆盖：
  ; 原目录覆盖升级直接读回旧配置（应用数据落 exe 同目录，见 AGENTS.md 铁律）
  ; PawnIO 驱动缺失时静默安装官方安装器（已装跳过，不降级/不覆盖现有版本）；
  ; 卸载 HWDash 不卸载 PawnIO（其他工具如 FanControl/LHM 也在用）
  ReadRegStr $0 HKLM "SYSTEM\CurrentControlSet\Services\PawnIO" "ImagePath"
  ${If} $0 == ""
    DetailPrint "未检测到 PawnIO 驱动，正在静默安装…"
    ExecWait '"$INSTDIR\pawnio\PawnIO_setup.exe" -install -silent' $1
    ${If} $1 == 3010
      MessageBox MB_OK|MB_ICONINFORMATION "PawnIO 驱动已安装，需要重启后内核传感器（CPU 温度/主板/内存条温度）才能显示。"
    ${ElseIf} $1 != 0
      MessageBox MB_OK|MB_ICONEXCLAMATION "PawnIO 驱动安装失败（错误码 $1），内核传感器将显示缺失，其余功能正常。可稍后手动运行 $INSTDIR\pawnio\PawnIO_setup.exe。"
    ${EndIf}
  ${EndIf}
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
  Delete "$INSTDIR\pawnio\NOTICE.md"
  Delete "$INSTDIR\pawnio\COPYING"
  Delete "$INSTDIR\pawnio\PawnIO_setup.exe"
  ; 不卸载 PawnIO 驱动：共享组件，其他工具可能在用
  RMDir "$INSTDIR\pawnio"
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
  MessageBox MB_YESNO "是否保留配置文件（settings.json 等）？$\n选「否」将一并删除。" IDYES keep_config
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
