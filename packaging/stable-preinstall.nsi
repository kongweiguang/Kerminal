; @author kongweiguang
; 安装阶段只确保主程序已退出，不读取或判定用户数据状态；二进制安装与用户数据迁移完全解耦。
; 首次启动新版 Kerminal 会自行完成自愈迁移，或在需要人工处理时打开原生 GPUI 恢复窗口。
Section "-Kerminal preflight"
  !insertmacro CheckMainAppRunning "preflight" 60
SectionEnd
