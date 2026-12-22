; Windows installer. Installs for the current user, so no administrator
; rights are needed; saved connections and settings are never touched.
;
;   makensis -DVERSION=2.0.0 -DBIN=<dir with the .exe files> -DOUT=<setup.exe> installer.nsi
;
; Silent: sqlvanta-windows-x64-setup.exe /S [/D=C:\path]

Unicode true
SetCompressor /SOLID lzma
!include MUI2.nsh
!include x64.nsh
!include FileFunc.nsh

!define APP "SQLvanta"
!define DEVELOPER "Senthil Nasa"
!define SITE "https://sqlvanta.senthilnasa.me"
!define UNINSTALL "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP}"

Name "${APP}"
OutFile "${OUT}"
BrandingText "${APP} ${VERSION} by ${DEVELOPER}"
RequestExecutionLevel user
InstallDir "$LOCALAPPDATA\Programs\${APP}"
InstallDirRegKey HKCU "Software\${APP}" "InstallDir"
ManifestDPIAware true

VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "${APP}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "FileDescription" "${APP} Setup"
VIAddVersionKey "CompanyName" "${DEVELOPER}"
VIAddVersionKey "LegalCopyright" "Copyright (c) 2026 ${DEVELOPER}"

!define MUI_ICON "sqlvanta.ico"
!define MUI_UNICON "sqlvanta.ico"
!define MUI_ABORTWARNING
!define MUI_WELCOMEPAGE_TEXT "This will install ${APP} ${VERSION}, developed by ${DEVELOPER}.$\r$\n$\r$\nA database client for MySQL, MariaDB, PostgreSQL, SQL Server, SQLite, Oracle, MongoDB and Redis.$\r$\n$\r$\n$_CLICK"
!define MUI_FINISHPAGE_RUN "$INSTDIR\sqlvanta.exe"
!define MUI_FINISHPAGE_LINK "${SITE}"
!define MUI_FINISHPAGE_LINK_LOCATION "${SITE}"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "..\..\LICENSE"
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; A running program cannot be replaced or removed.
!macro CloseFirst un
Function ${un}CloseFirst
  retry:
  IfFileExists "$INSTDIR\sqlvanta.exe" 0 done
  ClearErrors
  FileOpen $0 "$INSTDIR\sqlvanta.exe" a
  IfErrors 0 free
  MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "${APP} is running. Close it, then choose Retry." /SD IDCANCEL IDRETRY retry
  SetErrorLevel 2
  Abort "${APP} is running."
  free:
  FileClose $0
  done:
FunctionEnd
!macroend
!insertmacro CloseFirst ""
!insertmacro CloseFirst "un."

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "${APP} needs a 64-bit version of Windows." /SD IDOK
    Abort
  ${EndIf}
FunctionEnd

Section "${APP} (required)" Main
  SectionIn RO
  Call CloseFirst
  SetOutPath "$INSTDIR"
  File "${BIN}\sqlvanta.exe"
  File "${BIN}\sqlvanta-cli.exe"
  File "/oname=LICENSE.txt" "..\..\LICENSE"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateShortcut "$SMPROGRAMS\${APP}.lnk" "$INSTDIR\sqlvanta.exe"

  WriteRegStr HKCU "Software\${APP}" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL}" "DisplayName" "${APP}"
  WriteRegStr HKCU "${UNINSTALL}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL}" "Publisher" "${DEVELOPER}"
  WriteRegStr HKCU "${UNINSTALL}" "DisplayIcon" "$INSTDIR\sqlvanta.exe"
  WriteRegStr HKCU "${UNINSTALL}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL}" "URLInfoAbout" "${SITE}"
  WriteRegStr HKCU "${UNINSTALL}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINSTALL}" "EstimatedSize" $0
SectionEnd

Section /o "Desktop shortcut" Desktop
  CreateShortcut "$DESKTOP\${APP}.lnk" "$INSTDIR\sqlvanta.exe"
SectionEnd

!insertmacro MUI_FUNCTION_DESCRIPTION_BEGIN
  !insertmacro MUI_DESCRIPTION_TEXT ${Main} "The application, the command line tool and a Start menu entry."
  !insertmacro MUI_DESCRIPTION_TEXT ${Desktop} "An icon on the desktop."
!insertmacro MUI_FUNCTION_DESCRIPTION_END

; Only the installed files: connections and settings stay.
Section "Uninstall"
  Call un.CloseFirst
  Delete "$INSTDIR\sqlvanta.exe"
  Delete "$INSTDIR\sqlvanta-cli.exe"
  Delete "$INSTDIR\LICENSE.txt"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\${APP}.lnk"
  Delete "$DESKTOP\${APP}.lnk"
  DeleteRegKey HKCU "${UNINSTALL}"
  DeleteRegKey HKCU "Software\${APP}"
SectionEnd
