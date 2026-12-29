; Installs for the current user, without administrator rights.
; /S is silent. The app updates itself with /S --force-run --updated.

Unicode true
!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"

!define ID "io.github.vkpdeveloper.t3coderune"
; Its own folder and entry, so the Electron app stays as it is.
!define FOLDER "T3 Code Rune"
!define CLASSES "Software\Classes"
!define UNINSTALL "Software\Microsoft\Windows\CurrentVersion\Uninstall\${ID}"

Name "T3 Code Rune"
OutFile "${SETUP}"
InstallDir "$LOCALAPPDATA\Programs\${FOLDER}"
InstallDirRegKey HKCU "${UNINSTALL}" "InstallLocation"
RequestExecutionLevel user
SetCompressor /SOLID lzma
ManifestDPIAware true

VIProductVersion "${VERSION_NUMBERS}"
VIAddVersionKey "ProductName" "T3 Code Rune"
VIAddVersionKey "FileDescription" "T3 Code Rune"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "CompanyName" "T3 Code Rune contributors"
VIAddVersionKey "LegalCopyright" "Copyright (c) 2026 T3 Tools Inc. and contributors"

!define MUI_ICON "${FILES}\icon.ico"
!define MUI_UNICON "${FILES}\icon.ico"
!define MUI_FINISHPAGE_RUN "$INSTDIR\t3code.exe"
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; Waits until nothing runs from the folder. An updating app is still closing HelmR host/shim.
; Never ends a program itself: agents may be at work in it.
!macro WaitFor FILE
  StrCpy $1 0
  ${DoWhile} ${FileExists} "${FILE}"
    ClearErrors
    FileOpen $0 "${FILE}" a
    ${IfNot} ${Errors}
      FileClose $0
      ${ExitDo}
    ${EndIf}
    IntOp $1 $1 + 1
    ${If} $1 >= 60
      ${If} ${Silent}
        SetErrorLevel 2
        Quit
      ${EndIf}
      MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "T3 Code Rune is still running. Quit it, then try again." IDRETRY +2
      Quit
      StrCpy $1 0
    ${EndIf}
    Sleep 500
  ${Loop}
!macroend

Section "Install"
  !insertmacro WaitFor "$INSTDIR\t3code.exe"
  !insertmacro WaitFor "$INSTDIR\helmr-host.exe"
  !insertmacro WaitFor "$INSTDIR\helmr-t3shim.exe"

  ; Files an older version left behind would stay next to the new binaries.
  RMDir /r "$INSTDIR\resources"
  SetOutPath "$INSTDIR"
  File "${FILES}\t3code.exe"
  File "${FILES}\helmr-host.exe"
  File "${FILES}\helmr-t3shim.exe"
  File "${FILES}\icon.ico"
  File /r "${FILES}\resources"
  WriteUninstaller "$INSTDIR\uninstall.exe"

  CreateShortCut "$SMPROGRAMS\T3 Code Rune.lnk" "$INSTDIR\t3code.exe" "" "$INSTDIR\icon.ico"

  WriteRegStr HKCU "${CLASSES}\t3code" "" "URL:T3 Code Rune"
  WriteRegStr HKCU "${CLASSES}\t3code" "URL Protocol" ""
  WriteRegStr HKCU "${CLASSES}\t3code\DefaultIcon" "" "$INSTDIR\icon.ico"
  WriteRegStr HKCU "${CLASSES}\t3code\shell\open\command" "" '"$INSTDIR\t3code.exe" "%1"'

  ; The name and picture on notifications.
  WriteRegStr HKCU "${CLASSES}\AppUserModelId\${ID}" "DisplayName" "T3 Code Rune"
  WriteRegStr HKCU "${CLASSES}\AppUserModelId\${ID}" "IconUri" "$INSTDIR\icon.ico"

  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  WriteRegStr HKCU "${UNINSTALL}" "DisplayName" "T3 Code Rune"
  WriteRegStr HKCU "${UNINSTALL}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL}" "DisplayIcon" "$INSTDIR\icon.ico"
  WriteRegStr HKCU "${UNINSTALL}" "Publisher" "T3 Code Rune contributors"
  WriteRegStr HKCU "${UNINSTALL}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL}" "EstimatedSize" $0
  WriteRegDWORD HKCU "${UNINSTALL}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL}" "NoRepair" 1
SectionEnd

Function .onInstSuccess
  ${If} ${Silent}
    ${GetParameters} $0
    ClearErrors
    ${GetOptions} $0 "--force-run" $1
    ${IfNot} ${Errors}
      Exec '"$INSTDIR\t3code.exe"'
    ${EndIf}
  ${EndIf}
FunctionEnd

Section "Uninstall"
  !insertmacro WaitFor "$INSTDIR\t3code.exe"
  !insertmacro WaitFor "$INSTDIR\helmr-host.exe"
  !insertmacro WaitFor "$INSTDIR\helmr-t3shim.exe"

  Delete "$SMPROGRAMS\T3 Code Rune.lnk"
  Delete "$INSTDIR\t3code.exe"
  Delete "$INSTDIR\helmr-host.exe"
  Delete "$INSTDIR\helmr-t3shim.exe"
  Delete "$INSTDIR\icon.ico"
  RMDir /r "$INSTDIR\resources"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  ; The Electron app may have taken these over since.
  ReadRegStr $0 HKCU "${CLASSES}\t3code\shell\open\command" ""
  ${If} $0 == '"$INSTDIR\t3code.exe" "%1"'
    DeleteRegKey HKCU "${CLASSES}\t3code"
  ${EndIf}
  ReadRegStr $0 HKCU "${CLASSES}\AppUserModelId\${ID}" "IconUri"
  ${If} $0 == "$INSTDIR\icon.ico"
    DeleteRegKey HKCU "${CLASSES}\AppUserModelId\${ID}"
  ${EndIf}
  DeleteRegKey HKCU "${UNINSTALL}"
SectionEnd
