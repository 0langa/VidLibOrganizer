; Lets `sort-videos` be started from any terminal. It gets a folder of its own for that, or else
; the terminal would also find uninstall.exe.

!macro NSIS_HOOK_POSTINSTALL
  CreateDirectory "$INSTDIR\bin"
  ClearErrors
  CopyFiles /SILENT "$INSTDIR\sort-videos.exe" "$INSTDIR\bin"
  ${If} ${Errors}
    StrCpy $R9 "in use"
  ${Else}
    Delete "$INSTDIR\sort-videos.exe"
    nsExec::Exec '"$INSTDIR\bin\sort-videos.exe" --add-to-path'
    Pop $R9
  ${EndIf}
  ${If} $R9 != "0"
    MessageBox MB_OK|MB_ICONEXCLAMATION "VidLibOrganizer is installed, but sort-videos for the terminal isn't. Close it if it is open, then run this setup again." /SD IDOK
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::Exec '"$INSTDIR\bin\sort-videos.exe" --remove-from-path'
  Pop $R9
  Delete "$INSTDIR\bin\sort-videos.exe"
  RMDir "$INSTDIR\bin"
!macroend
