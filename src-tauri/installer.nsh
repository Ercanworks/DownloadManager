; Up to 1.3.3 yt-dlp ran in an embedded Python; an update over it would leave 90 MB behind.
!macro NSIS_HOOK_POSTINSTALL
  RMDir /r "$INSTDIR\bin\python"
  Delete "$INSTDIR\bin\ytdlp_worker.py"
!macroend
