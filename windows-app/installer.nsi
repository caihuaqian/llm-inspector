; LLM Inspector Windows x64 NSIS Installer Script
Unicode True
SetCompressor /SOLID lzma

!ifndef VERSION
  !define VERSION "0.30.8"
!endif
!ifndef STAGE_DIR
  !define STAGE_DIR "stage"
!endif
!ifndef OUT_EXE
  !define OUT_EXE "LLM-Inspector-${VERSION}-windows-x64-setup.exe"
!endif

!define APP_NAME "LLM Inspector"
!define APP_EXE "LLM Inspector.exe"
!define PUBLISHER "LLM Inspector Open Source Contributors"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\LLM Inspector"

Name "${APP_NAME} ${VERSION}"
OutFile "${OUT_EXE}"
InstallDir "$LOCALAPPDATA\Programs\LLM Inspector"
InstallDirRegKey HKCU "${UNINST_KEY}" "InstallLocation"
RequestExecutionLevel user
BrandingText "${APP_NAME} ${VERSION}"

!include "MUI2.nsh"

!define MUI_ICON "..\ui\src-tauri\icons\icon.ico"
!define MUI_UNICON "..\ui\src-tauri\icons\icon.ico"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "${APP_NAME}"
VIAddVersionKey "FileDescription" "${APP_NAME} Setup"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "MIT License"

Section "Install"
  ; Gracefully stop existing user-level instance before overwriting binaries
  nsExec::ExecToStack 'taskkill /F /IM "LLM Inspector.exe"'
  Pop $0
  Pop $1
  Sleep 500

  SetOutPath "$INSTDIR"
  File "${STAGE_DIR}\LLM Inspector.exe"
  File "${STAGE_DIR}\lis-capture-windows.exe"
  File "${STAGE_DIR}\llm-inspector.exe"
  File "${STAGE_DIR}\WinDivert.dll"
  File "${STAGE_DIR}\WinDivert64.sys"
  File "${STAGE_DIR}\WinDivert-LICENSE.txt"
  File "${STAGE_DIR}\LICENSE"
  File "${STAGE_DIR}\README-Windows.txt"

  WriteUninstaller "$INSTDIR\Uninstall.exe"

  CreateShortcut "$SMPROGRAMS\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0
  CreateShortcut "$DESKTOP\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0

  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "${PUBLISHER}"
  WriteRegStr HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\${APP_EXE},0"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1
SectionEnd

Section "Uninstall"
  nsExec::ExecToStack 'taskkill /F /IM "LLM Inspector.exe"'
  Pop $0
  Pop $1
  Sleep 1200

  Delete "$DESKTOP\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}.lnk"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "LLMInspector"

  Delete "$INSTDIR\LLM Inspector.exe"
  Delete "$INSTDIR\lis-capture-windows.exe"
  Delete "$INSTDIR\llm-inspector.exe"
  Delete "$INSTDIR\WinDivert.dll"
  Delete "$INSTDIR\WinDivert64.sys"
  Delete "$INSTDIR\WinDivert-LICENSE.txt"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\README-Windows.txt"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINST_KEY}"
SectionEnd
