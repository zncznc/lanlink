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

  ; 如果旧进程正在后台运行，先温和结束避免覆盖失败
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

  ; 注册最高权限计划任务 LanlinkElevated，使后续双击启动免 UAC 自动以管理员运行
  nsExec::ExecToStack "powershell.exe -NoProfile -ExecutionPolicy Bypass -Command $\"$$svc = New-Object -ComObject Schedule.Service; $$svc.Connect(); $$root = $$svc.GetFolder('\'); $$def = $$svc.NewTask(0); $$def.Principal.UserId = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name; $$def.Principal.LogonType = 3; $$def.Principal.RunLevel = 1; $$def.Settings.Enabled = $$true; $$def.Settings.AllowDemandStart = $$true; $$def.Settings.DisallowStartIfOnBatteries = $$false; $$def.Settings.StopIfGoingOnBatteries = $$false; $$def.Settings.ExecutionTimeLimit = 'PT0S'; $$def.Settings.MultipleInstances = 0; $$act = $$def.Actions.Create(0); $$act.Path = '$INSTDIR\lanlink-gui.exe'; $$act.Arguments = '--from-task'; $$act.WorkingDirectory = '$INSTDIR'; $$root.RegisterTaskDefinition('LanlinkElevated', $$def, 6, $$null, $$null, 3, 'D:(A;;GRGX;;;IU)(A;;GA;;;BA)(A;;GA;;;SY)') | Out-Null$\""
  Pop $0
SectionEnd

Section "Uninstall"
  nsExec::ExecToStack 'taskkill /IM lanlink-gui.exe /F'
  Pop $0
  nsExec::ExecToStack 'schtasks /Delete /TN "LanlinkElevated" /F'
  Pop $0
  nsExec::ExecToStack 'schtasks /Delete /TN "LanlinkAutostart" /F'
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
