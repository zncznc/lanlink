!include "MUI2.nsh"

!ifndef VERSION
  !define VERSION "0.9.0"
!endif
!ifndef SRC_DIR
  !define SRC_DIR "D:\lanlink\release\_pkg_tmp"
!endif
!ifndef OUT_FILE
  !define OUT_FILE "D:\lanlink\release\lanlink-${VERSION}-setup.exe"
!endif

Name "lanlink 远程控制 v${VERSION}"
OutFile "${OUT_FILE}"
InstallDir "D:\lanlink\app"
InstallDirRegKey HKCU "Software\Lanlink" "InstallDir"
RequestExecutionLevel admin
SetCompressor /SOLID lzma
Unicode true

!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\lanlink-gui.exe"
!define MUI_FINISHPAGE_RUN_TEXT "立即启动 lanlink 远程控制"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "SimpChinese"

Section "lanlink 主程序" SecMain
  SetOutPath "$INSTDIR"

  ; 如果旧服务或旧进程正在后台运行，先停止避免覆盖失败
  nsExec::ExecToStack 'sc stop LanlinkService'
  Pop $0
  Sleep 1200
  nsExec::ExecToStack 'taskkill /IM lanlink-gui.exe /F'
  Pop $0
  nsExec::ExecToStack 'taskkill /IM lanlink-client.exe /F'
  Pop $0
  nsExec::ExecToStack 'taskkill /IM lanlink-host.exe /F'
  Pop $0

  File "${SRC_DIR}\lanlink-gui.exe"
  File "${SRC_DIR}\lanlink-client.exe"
  File "${SRC_DIR}\lanlink-host.exe"
  File "${SRC_DIR}\lanlink-server.exe"

  WriteRegStr HKCU "Software\Lanlink" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Lanlink" "DisplayName" "lanlink 远程控制"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Lanlink" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Lanlink" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteUninstaller "$INSTDIR\Uninstall.exe"

  CreateDirectory "$SMPROGRAMS\lanlink"
  CreateShortcut "$SMPROGRAMS\lanlink\lanlink 远程控制.lnk" "$INSTDIR\lanlink-gui.exe"
  CreateShortcut "$SMPROGRAMS\lanlink\卸载 lanlink.lnk" "$INSTDIR\Uninstall.exe"
  CreateShortcut "$DESKTOP\lanlink 远程控制.lnk" "$INSTDIR\lanlink-gui.exe"

  ; 清理可能残留的旧版计划任务，统一改为 Windows SYSTEM 服务常驻
  nsExec::ExecToStack 'schtasks /Delete /TN "LanlinkElevated" /F'
  Pop $0
  nsExec::ExecToStack 'schtasks /Delete /TN "LanlinkAutostart" /F'
  Pop $0

  ; 放行 Windows 防火墙（含 Tailscale 等公用网络配置文件），允许直连端口 21117 入站
  nsExec::ExecToStack 'netsh advfirewall firewall delete rule name="lanlink-host"'
  Pop $0
  nsExec::ExecToStack 'netsh advfirewall firewall add rule name="lanlink-host" dir=in action=allow program="$INSTDIR\lanlink-host.exe" enable=yes profile=any'
  Pop $0

  ; 注册并启动 SYSTEM 服务 LanlinkService（支持锁屏/UAC/高权限窗口远控）
  nsExec::ExecToStack 'sc delete LanlinkService'
  Pop $0
  Sleep 500
  nsExec::ExecToStack 'sc create LanlinkService binPath= "\"$INSTDIR\lanlink-host.exe\" --service" start= auto DisplayName= "lanlink 远程控制服务"'
  Pop $0
  nsExec::ExecToStack 'sc description LanlinkService "lanlink 内网远控 SYSTEM 服务，支持锁屏、UAC 安全桌面与提权窗口操作"'
  Pop $0
  nsExec::ExecToStack 'sc failure LanlinkService reset= 60 actions= restart/3000/restart/3000/restart/5000'
  Pop $0
  nsExec::ExecToStack 'sc start LanlinkService'
  Pop $0
SectionEnd

Section "Uninstall"
  nsExec::ExecToStack 'sc stop LanlinkService'
  Pop $0
  Sleep 1200
  nsExec::ExecToStack 'sc delete LanlinkService'
  Pop $0
  nsExec::ExecToStack 'schtasks /Delete /TN "LanlinkElevated" /F'
  Pop $0
  nsExec::ExecToStack 'schtasks /Delete /TN "LanlinkAutostart" /F'
  Pop $0
  nsExec::ExecToStack 'taskkill /IM lanlink-gui.exe /F'
  Pop $0
  nsExec::ExecToStack 'taskkill /IM lanlink-host.exe /F'
  Pop $0
  nsExec::ExecToStack 'netsh advfirewall firewall delete rule name="lanlink-host"'
  Pop $0
  Delete "$DESKTOP\lanlink 远程控制.lnk"
  Delete "$SMPROGRAMS\lanlink\lanlink 远程控制.lnk"
  Delete "$SMPROGRAMS\lanlink\卸载 lanlink.lnk"
  RMDir "$SMPROGRAMS\lanlink"
  Delete "$INSTDIR\lanlink-gui.exe"
  Delete "$INSTDIR\lanlink-client.exe"
  Delete "$INSTDIR\lanlink-host.exe"
  Delete "$INSTDIR\lanlink-server.exe"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Lanlink"
  DeleteRegKey HKCU "Software\Lanlink"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "Lanlink"
SectionEnd
