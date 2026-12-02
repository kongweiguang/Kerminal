; @author kongweiguang
; 在安装器替换旧版之前先确保主程序已退出并运行只读迁移预检；仅在需要跨格式迁移或恢复时要求后台辅助进程退出。
Section "-Kerminal migration preflight"
  !insertmacro CheckMainAppRunning "preflight" 60

  InitPluginsDir
  SetOutPath "$PLUGINSDIR"
  File /oname=kerminal-migrate.exe "@MIGRATION_HELPER@"
  ; 安装器专用预检输出 UTF-16LE BOM，且拒绝相对环境根，避免临时工作目录改变数据来源。
  nsExec::ExecToStack '"$PLUGINSDIR\kerminal-migrate.exe" --installer-dry-run'
  Pop $0
  Pop $1
  ${If} $0 != 0
    SetDetailsView show
    DetailPrint "Kerminal data preflight failed (exit code: $0)."
    ${If} $1 != ""
      DetailPrint "Preflight report (NSIS output limit may truncate it):"
      DetailPrint "$1"
    ${Else}
      DetailPrint "No preflight report was returned; the helper may not have started."
    ${EndIf}
    ${If} $0 == -1073741515
      DetailPrint "Windows reported STATUS_DLL_NOT_FOUND (0xC0000135): a required system DLL is missing."
      IfSilent +2 0
        MessageBox MB_OK|MB_ICONSTOP "Kerminal preflight helper could not start because a required Windows system DLL is missing (exit code: -1073741515 / 0xC0000135).$\r$\n$\r$\nPlease update Windows or install Microsoft Visual C++ Redistributable (x64), then retry. Your existing installation has not been changed."
    ${Else}
      IfSilent +2 0
        MessageBox MB_OK|MB_ICONSTOP "Kerminal data preflight failed (exit code: $0). See the installation details for the report, which may be truncated. Close all Kerminal instances and retry. Your existing installation has not been changed."
    ${EndIf}
    SetErrorLevel 1
    Abort
  ${EndIf}

  ; 仅在检测到旧数据格式或待恢复事务时要求 kerminal-mcp/kerminal-plugin 退出，避免与新版首次启动迁移并发写。
  ; 同格式日常升级直接放行，由 Install 阶段的同卷热替换无缝更新，外部 MCP 客户端无需关闭。
  ${StrLoc} $R0 "$1" '"readiness":"legacy"' ">"
  ${StrLoc} $R1 "$1" '"recoveryPending":true' ">"
  ${If} $R0 != ""
  ${OrIf} $R1 != ""
    DetailPrint "Data migration is required on next launch; checking background helper processes..."
    !insertmacro CheckHelperAppsRunning "preflight"
  ${EndIf}
SectionEnd
