; Uninstalling also removes the service for using this PC while it's locked, if it was turned
; on (Windows asks for an administrator). Not when an update replaces the app.
!macro NSIS_HOOK_PREUNINSTALL
  ${If} $UpdateMode <> 1
    ReadRegStr $0 HKLM "SYSTEM\CurrentControlSet\Services\PairlyLock" "ImagePath"
    ${If} $0 != ""
      ExecShellWait "runas" "$INSTDIR\${MAINBINARYNAME}.exe" "--lock-remove"
    ${EndIf}
  ${EndIf}
!macroend
