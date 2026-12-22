; HWDash 原生版 NSIS 安装脚本（perMachine，与旧 Tauri 版安装模式一致）
; 构建：makensis /DSTAGE=<staging目录> HWDash.nsi
; staging 需含 HWDash.exe、hwdash-sidecar.exe、PresentMon64.exe 及两份许可文本
; （由 native/build-release.ps1 生成）。覆盖升级不触碰三份 JSON 配置。

Unicode True
RequestExecutionLevel admin
SetCompressor /SOLID lzma

!ifndef STAGE
  !define STAGE "..\dist-native"
!endif
!ifndef VERSION
  !define VERSION "0.4.6"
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
!define MUI_ICON "..\..\src-tauri\icons\icon.ico"
!define MUI_UNICON "..\..\src-tauri\icons\icon.ico"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

Section "Install"
  SetShellVarContext all
  SetOutPath "$INSTDIR"
  ; 升级前结束旧进程，避免 exe 被占用（配置已由应用节流落盘）
  nsExec::ExecToLog 'taskkill /IM HWDash.exe /F'
  nsExec::ExecToLog 'taskkill /IM hwdash-native.exe /F'
  nsExec::ExecToLog 'taskkill /IM hwdash-sidecar.exe /F'
  Sleep 500
  File "${STAGE}\HWDash.exe"
  File "${STAGE}\hwdash-sidecar.exe"
  File "${STAGE}\PresentMon64.exe"
  File "${STAGE}\PresentMon-LICENSE.txt"
  File "${STAGE}\PresentMon-THIRD-PARTY.txt"
  ; settings.json / window-state.json / widget-window-state.json 不安装、不覆盖：
  ; 原目录覆盖升级直接读回旧配置（应用数据落 exe 同目录，见 AGENTS.md 铁律）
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
  nsExec::ExecToLog 'taskkill /IM hwdash-sidecar.exe /F'
  Sleep 500
  Delete "$INSTDIR\HWDash.exe"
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
