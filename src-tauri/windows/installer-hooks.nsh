; 通常のアンインストールで、削除する実行ファイルのログイン時起動登録を解除する。
!define TIMEINLAY_RUN_KEY "Software\Microsoft\Windows\CurrentVersion\Run"

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode <> 1
    Push $0
    ReadRegStr $0 HKCU "${TIMEINLAY_RUN_KEY}" "${BUNDLEID}"
    ${If} $0 S== "$\"$INSTDIR\${MAINBINARYNAME}.exe$\" --login-startup"
      DeleteRegValue HKCU "${TIMEINLAY_RUN_KEY}" "${BUNDLEID}"
    ${EndIf}
    ReadRegStr $0 HKCU "${TIMEINLAY_RUN_KEY}" "${PRODUCTNAME}"
    ${If} $0 S== "$\"$INSTDIR\${MAINBINARYNAME}.exe$\""
    ${OrIf} $0 S== "$\"$INSTDIR\${MAINBINARYNAME}.exe$\" --login-startup"
      DeleteRegValue HKCU "${TIMEINLAY_RUN_KEY}" "${PRODUCTNAME}"
    ${EndIf}
    Pop $0
  ${EndIf}
!macroend
