; KDM installer (per user, no admin). Build: makensis /DVERSION=1.0.1 installer\kdm.nsi
Unicode true
!ifndef VERSION
  !define VERSION "1.0.0"
!endif
!define APP "KDM"
!define LONGNAME "KDM by Kermi"
!define UNINST "Software\Microsoft\Windows\CurrentVersion\Uninstall\KermiKDM"
!define SRC "${__FILEDIR__}\.."

!include "MUI2.nsh"

Name "${LONGNAME}"
OutFile "${SRC}\target\release\KDM-Setup-${VERSION}.exe"
InstallDir "$LOCALAPPDATA\Programs\KDM"
InstallDirRegKey HKCU "${UNINST}" "InstallLocation"
RequestExecutionLevel user
SetCompressor /SOLID lzma
BrandingText "Kermi"
VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "${LONGNAME}"
VIAddVersionKey "CompanyName" "Kermi"
VIAddVersionKey "FileDescription" "KDM installer"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "Kermi"

!define MUI_ICON "${SRC}\app\assets\kdm.ico"
!define MUI_UNICON "${SRC}\app\assets\kdm.ico"
!define MUI_WELCOMEFINISHPAGE_BITMAP "${SRC}\app\assets\installer-side.bmp"
!define MUI_UNWELCOMEFINISHPAGE_BITMAP "${SRC}\app\assets\installer-side.bmp"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\KDM.exe"
!define MUI_FINISHPAGE_RUN_TEXT "$(RunKdm)"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "Arabic"
LangString RunKdm ${LANG_ENGLISH} "Open KDM now"
LangString RunKdm ${LANG_ARABIC} "افتح KDM دلوقتي"
LangString Desk ${LANG_ENGLISH} "KDM"
LangString Desk ${LANG_ARABIC} "KDM"

Function .onInit
  !insertmacro MUI_LANGDLL_DISPLAY
FunctionEnd

Section "KDM" SecMain
  ; close a running copy so its exe can be replaced
  nsExec::Exec 'taskkill /IM KDM.exe /F'
  Sleep 800
  SetOutPath "$INSTDIR"
  File "${SRC}\target\release\KDM.exe"
  Delete "$INSTDIR\kdm.ico"
  Delete "$INSTDIR\kdm-*.ico"
  File "/oname=kdm-${VERSION}.ico" "${SRC}\app\assets\kdm.ico"
  WriteUninstaller "$INSTDIR\Uninstall KDM.exe"

  CreateDirectory "$SMPROGRAMS\Kermi"
  CreateShortcut "$SMPROGRAMS\Kermi\KDM.lnk" "$INSTDIR\KDM.exe" "" "$INSTDIR\kdm-${VERSION}.ico" 0
  CreateShortcut "$DESKTOP\KDM.lnk" "$INSTDIR\KDM.exe" "" "$INSTDIR\kdm-${VERSION}.ico" 0

  WriteRegStr HKCU "${UNINST}" "DisplayName" "${LONGNAME}"
  WriteRegStr HKCU "${UNINST}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINST}" "Publisher" "Kermi"
  WriteRegStr HKCU "${UNINST}" "URLInfoAbout" "https://kermi.one/kdm"
  WriteRegStr HKCU "${UNINST}" "DisplayIcon" "$INSTDIR\kdm-${VERSION}.ico"
  WriteRegStr HKCU "${UNINST}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST}" "UninstallString" '"$INSTDIR\Uninstall KDM.exe"'
  WriteRegDWORD HKCU "${UNINST}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST}" "NoRepair" 1
  WriteRegDWORD HKCU "${UNINST}" "EstimatedSize" 16000
SectionEnd

Section "Uninstall"
  nsExec::Exec 'taskkill /IM KDM.exe /F'
  nsExec::Exec 'taskkill /IM kdm-nmhost.exe /F'
  Sleep 800
  Delete "$INSTDIR\KDM.exe"
  Delete "$INSTDIR\KDM.exe.old"
  Delete "$INSTDIR\kdm.ico"
  Delete "$INSTDIR\kdm-*.ico"
  Delete "$INSTDIR\Uninstall KDM.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\Kermi\KDM.lnk"
  RMDir "$SMPROGRAMS\Kermi"
  Delete "$DESKTOP\KDM.lnk"
  DeleteRegKey HKCU "${UNINST}"
  DeleteRegKey HKCU "Software\Google\Chrome\NativeMessagingHosts\one.kermi.kdm"
  DeleteRegKey HKCU "Software\Microsoft\Edge\NativeMessagingHosts\one.kermi.kdm"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Kermi KDM"
  ; downloads and settings in %APPDATA%\Kermi\KDM are kept on purpose
SectionEnd
