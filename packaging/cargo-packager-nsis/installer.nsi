; 来源：cargo-packager 0.11.8 src/package/nsis/installer.nsi，MIT 许可，见同目录 LICENSE_MIT。
; Kerminal 正式安装包的改动：覆盖旧安装、拒绝降级，并在进程仍运行时中止而不强制结束。
; @author kongweiguang
; Set the compression algorithm.
!if "{{compression}}" == ""
  SetCompressor /SOLID lzma
!else
  SetCompressor /SOLID "{{compression}}"
!endif

Unicode true

!include MUI2.nsh
!include FileFunc.nsh
!include x64.nsh
!include WordFunc.nsh
!include "FileAssociation.nsh"
!include "StrFunc.nsh"
${StrCase}
${StrLoc}

!define MANUFACTURER "{{manufacturer}}"
!define PRODUCTNAME "{{product_name}}"
!define VERSION "{{version}}"
!define VERSIONWITHBUILD "{{version_with_build}}"
!define SHORTDESCRIPTION "{{short_description}}"
!define INSTALLMODE "{{install_mode}}"
!define LICENSE "{{license}}"
!define INSTALLERICON "{{installer_icon}}"
!define SIDEBARIMAGE "{{sidebar_image}}"
!define HEADERIMAGE "{{header_image}}"
!define MAINBINARYNAME "{{main_binary_name}}"
!define MAINBINARYSRCPATH "{{main_binary_path}}"
!define IDENTIFIER "{{identifier}}"
!define COPYRIGHT "{{copyright}}"
!define OUTFILE "{{out_file}}"
!define ARCH "{{arch}}"
!define PLUGINSPATH "{{additional_plugins_path}}"
!define ALLOWDOWNGRADES "{{allow_downgrades}}"
!define DISPLAYLANGUAGESELECTOR "{{display_language_selector}}"
!define UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCTNAME}"
!define MANUPRODUCTKEY "Software\${MANUFACTURER}\${PRODUCTNAME}"
!define UNINSTALLERSIGNCOMMAND "{{uninstaller_sign_cmd}}"
!define ESTIMATEDSIZE "{{estimated_size}}"

Name "${PRODUCTNAME}"
BrandingText "${COPYRIGHT}"
OutFile "${OUTFILE}"

VIProductVersion "${VERSIONWITHBUILD}"
VIAddVersionKey "ProductName" "${PRODUCTNAME}"
VIAddVersionKey "FileDescription" "${SHORTDESCRIPTION}"
VIAddVersionKey "LegalCopyright" "${COPYRIGHT}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"

; Plugins path, currently exists for linux only
!if "${PLUGINSPATH}" != ""
    !addplugindir "${PLUGINSPATH}"
!endif

!if "${UNINSTALLERSIGNCOMMAND}" != ""
  !uninstfinalize '${UNINSTALLERSIGNCOMMAND}'
!endif

; Handle install mode, `perUser`, `perMachine` or `both`
!if "${INSTALLMODE}" == "perMachine"
  RequestExecutionLevel highest
!endif

!if "${INSTALLMODE}" == "currentUser"
  RequestExecutionLevel user
!endif

!if "${INSTALLMODE}" == "both"
  !define MULTIUSER_MUI
  !define MULTIUSER_INSTALLMODE_INSTDIR "${PRODUCTNAME}"
  !define MULTIUSER_INSTALLMODE_COMMANDLINE
  !if "${ARCH}" == "x64"
    !define MULTIUSER_USE_PROGRAMFILES64
  !else if "${ARCH}" == "arm64"
    !define MULTIUSER_USE_PROGRAMFILES64
  !endif
  !define MULTIUSER_INSTALLMODE_DEFAULT_REGISTRY_KEY "${UNINSTKEY}"
  !define MULTIUSER_INSTALLMODE_DEFAULT_REGISTRY_VALUENAME "CurrentUser"
  !define MULTIUSER_INSTALLMODEPAGE_SHOWUSERNAME
  !define MULTIUSER_INSTALLMODE_FUNCTION RestorePreviousInstallLocation
  !define MULTIUSER_EXECUTIONLEVEL Highest
  !include MultiUser.nsh
!endif

; installer icon
!if "${INSTALLERICON}" != ""
  !define MUI_ICON "${INSTALLERICON}"
!endif

; installer sidebar image
!if "${SIDEBARIMAGE}" != ""
  !define MUI_WELCOMEFINISHPAGE_BITMAP "${SIDEBARIMAGE}"
!endif

; installer header image
!if "${HEADERIMAGE}" != ""
  !define MUI_HEADERIMAGE
  !define MUI_HEADERIMAGE_BITMAP  "${HEADERIMAGE}"
!endif

; Define registry key to store installer language
!define MUI_LANGDLL_REGISTRY_ROOT "HKCU"
!define MUI_LANGDLL_REGISTRY_KEY "${MANUPRODUCTKEY}"
!define MUI_LANGDLL_REGISTRY_VALUENAME "Installer Language"

; Installer pages, must be ordered as they appear
; 1. Welcome Page
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
!insertmacro MUI_PAGE_WELCOME

; 2. License Page (if defined)
!if "${LICENSE}" != ""
  !define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
  !insertmacro MUI_PAGE_LICENSE "${LICENSE}"
!endif

; 3. Install mode (if it is set to `both`)
!if "${INSTALLMODE}" == "both"
  !define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
  !insertmacro MULTIUSER_PAGE_INSTALLMODE
!endif


; 4. Custom page to ask user if he wants to reinstall/uninstall
;    only if a previous installtion was detected
Var ReinstallPageCheck
Var PassiveMode
; PassiveMode 必须在任何页面回调或函数首次引用它之前声明，避免 NSIS warning 6000。
; 正式版使用覆盖升级，不调用旧卸载器；保留上游函数便于核对后续版本差异。
Function PageReinstall
  ; Uninstall previous WiX installation if exists.
  ;
  ; A WiX installer stores the isntallation info in registry
  ; using a UUID and so we have to loop through all keys under
  ; `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall`
  ; and check if `DisplayName` and `Publisher` keys match ${PRODUCTNAME} and ${MANUFACTURER}
  ;
  ; This has a potentional issue that there maybe another installation that matches
  ; our ${PRODUCTNAME} and ${MANUFACTURER} but wasn't installed by our WiX installer,
  ; however, this should be fine since the user will have to confirm the uninstallation
  ; and they can chose to abort it if doesn't make sense.
  StrCpy $0 0
  wix_loop:
    EnumRegKey $1 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall" $0
    StrCmp $1 "" wix_done ; Exit loop if there is no more keys to loop on
    IntOp $0 $0 + 1
    ReadRegStr $R0 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\$1" "DisplayName"
    ReadRegStr $R1 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\$1" "Publisher"
    StrCmp "$R0$R1" "${PRODUCTNAME}${MANUFACTURER}" 0 wix_loop
    ReadRegStr $R0 HKLM "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\$1" "UninstallString"
    ${StrCase} $R1 $R0 "L"
    ${StrLoc} $R0 $R1 "msiexec" ">"
    StrCmp $R0 0 0 wix_done
    StrCpy $R7 "wix"
    StrCpy $R6 "SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\$1"
    Goto compare_version
  wix_done:

  ; Check if there is an existing installation, if not, abort the reinstall page
  ReadRegStr $R0 SHCTX "${UNINSTKEY}" ""
  ReadRegStr $R1 SHCTX "${UNINSTKEY}" "UninstallString"
  ${IfThen} "$R0$R1" == "" ${|} Abort ${|}

  ; Compare this installar version with the existing installation
  ; and modify the messages presented to the user accordingly
  compare_version:
  StrCpy $R4 "$(older)"
  ${If} $R7 == "wix"
    ReadRegStr $R0 HKLM "$R6" "DisplayVersion"
  ${Else}
    ReadRegStr $R0 SHCTX "${UNINSTKEY}" "DisplayVersion"
  ${EndIf}
  ${IfThen} $R0 == "" ${|} StrCpy $R4 "$(unknown)" ${|}

  nsis_tauri_utils::SemverCompare "${VERSION}" $R0
  Pop $R0
  ; Reinstalling the same version
  ${If} $R0 == 0
    StrCpy $R1 "$(alreadyInstalledLong)"
    StrCpy $R2 "$(addOrReinstall)"
    StrCpy $R3 "$(uninstallApp)"
    !insertmacro MUI_HEADER_TEXT "$(alreadyInstalled)" "$(chooseMaintenanceOption)"
    StrCpy $R5 "2"
  ; Upgrading
  ${ElseIf} $R0 == 1
    StrCpy $R1 "$(olderOrUnknownVersionInstalled)"
    StrCpy $R2 "$(uninstallBeforeInstalling)"
    StrCpy $R3 "$(dontUninstall)"
    !insertmacro MUI_HEADER_TEXT "$(alreadyInstalled)" "$(choowHowToInstall)"
    StrCpy $R5 "1"
  ; Downgrading
  ${ElseIf} $R0 == -1
    StrCpy $R1 "$(newerVersionInstalled)"
    StrCpy $R2 "$(uninstallBeforeInstalling)"
    !if "${ALLOWDOWNGRADES}" == "true"
      StrCpy $R3 "$(dontUninstall)"
    !else
      StrCpy $R3 "$(dontUninstallDowngrade)"
    !endif
    !insertmacro MUI_HEADER_TEXT "$(alreadyInstalled)" "$(choowHowToInstall)"
    StrCpy $R5 "1"
  ${Else}
    Abort
  ${EndIf}

  Call SkipIfPassive

  nsDialogs::Create 1018
  Pop $R4
  ${IfThen} $(^RTL) == 1 ${|} nsDialogs::SetRTL $(^RTL) ${|}

  ${NSD_CreateLabel} 0 0 100% 24u $R1
  Pop $R1

  ${NSD_CreateRadioButton} 30u 50u -30u 8u $R2
  Pop $R2
  ${NSD_OnClick} $R2 PageReinstallUpdateSelection

  ${NSD_CreateRadioButton} 30u 70u -30u 8u $R3
  Pop $R3
  ; disable this radio button if downgrading and downgrades are disabled
  !if "${ALLOWDOWNGRADES}" == "false"
    ${IfThen} $R0 == -1 ${|} EnableWindow $R3 0 ${|}
  !endif
  ${NSD_OnClick} $R3 PageReinstallUpdateSelection

  ; Check the first radio button if this the first time
  ; we enter this page or if the second button wasn't
  ; selected the last time we were on this page
  ${If} $ReinstallPageCheck != 2
    SendMessage $R2 ${BM_SETCHECK} ${BST_CHECKED} 0
  ${Else}
    SendMessage $R3 ${BM_SETCHECK} ${BST_CHECKED} 0
  ${EndIf}

  ${NSD_SetFocus} $R2
  nsDialogs::Show
FunctionEnd
Function PageReinstallUpdateSelection
  ${NSD_GetState} $R2 $R1
  ${If} $R1 == ${BST_CHECKED}
    StrCpy $ReinstallPageCheck 1
  ${Else}
    StrCpy $ReinstallPageCheck 2
  ${EndIf}
FunctionEnd
Function PageLeaveReinstall
  ${NSD_GetState} $R2 $R1

  ; $R5 holds whether we are reinstalling the same version or not
  ; $R5 == "1" -> different versions
  ; $R5 == "2" -> same version
  ;
  ; $R1 holds the radio buttons state. its meaning is dependant on the context
  StrCmp $R5 "1" 0 +2 ; Existing install is not the same version?
    StrCmp $R1 "1" reinst_uninstall reinst_done ; $R1 == "1", then user chose to uninstall existing version, otherwise skip uninstalling
  StrCmp $R1 "1" reinst_done ; Same version? skip uninstalling

  reinst_uninstall:
    HideWindow
    ClearErrors

    ${If} $R7 == "wix"
      ReadRegStr $R1 HKLM "$R6" "UninstallString"
      ExecWait '$R1' $0
    ${Else}
      ReadRegStr $4 SHCTX "${MANUPRODUCTKEY}" ""
      ReadRegStr $R1 SHCTX "${UNINSTKEY}" "UninstallString"
      ExecWait '$R1 /P _?=$4' $0
    ${EndIf}

    BringToFront

    ${IfThen} ${Errors} ${|} StrCpy $0 2 ${|} ; ExecWait failed, set fake exit code

    ${If} $0 <> 0
    ${OrIf} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
      ${If} $0 = 1 ; User aborted uninstaller?
        StrCmp $R5 "2" 0 +2 ; Is the existing install the same version?
          Quit ; ...yes, already installed, we are done
        Abort
      ${EndIf}
      IfSilent reinst_uninstall_abort 0
      ${IfThen} $PassiveMode == 1 ${|} Goto reinst_uninstall_abort ${|}
      MessageBox MB_ICONEXCLAMATION "$(unableToUninstall)"
      reinst_uninstall_abort:
      Abort
    ${Else}
      StrCpy $0 $R1 1
      ${IfThen} $0 == '"' ${|} StrCpy $R1 $R1 -1 1 ${|} ; Strip quotes from UninstallString
      Delete $R1
      RMDir $INSTDIR
    ${EndIf}
  reinst_done:
FunctionEnd

; 5. Choose install directoy page
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
!insertmacro MUI_PAGE_DIRECTORY

; 6. Start menu shortcut page
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
Var AppStartMenuFolder
!insertmacro MUI_PAGE_STARTMENU Application $AppStartMenuFolder

; 7. Installation page
!insertmacro MUI_PAGE_INSTFILES

; 8. Finish page
;
; Don't auto jump to finish page after installation page,
; because the installation page has useful info that can be used debug any issues with the installer.
!define MUI_FINISHPAGE_NOAUTOCLOSE
; Use show readme button in the finish page as a button create a desktop shortcut
!define MUI_FINISHPAGE_SHOWREADME
!define MUI_FINISHPAGE_SHOWREADME_TEXT "$(createDesktop)"
!define MUI_FINISHPAGE_SHOWREADME_FUNCTION CreateDesktopShortcut
; Show run app after installation.
!define MUI_FINISHPAGE_RUN "$INSTDIR\${MAINBINARYNAME}.exe"
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
!insertmacro MUI_PAGE_FINISH

; Uninstaller Pages
; 1. Confirm uninstall page
{{#if appdata_paths}}
Var DeleteAppDataCheckbox
Var DeleteAppDataCheckboxState
!define /ifndef WS_EX_LAYOUTRTL         0x00400000
!define MUI_PAGE_CUSTOMFUNCTION_SHOW un.ConfirmShow
Function un.ConfirmShow
    FindWindow $1 "#32770" "" $HWNDPARENT ; Find inner dialog
    ${If} $(^RTL) == 1
      System::Call 'USER32::CreateWindowEx(i${__NSD_CheckBox_EXSTYLE}|${WS_EX_LAYOUTRTL},t"${__NSD_CheckBox_CLASS}",t "$(deleteAppData)",i${__NSD_CheckBox_STYLE},i 50,i 100,i 400, i 25,i$1,i0,i0,i0)i.s'
    ${Else}
      System::Call 'USER32::CreateWindowEx(i${__NSD_CheckBox_EXSTYLE},t"${__NSD_CheckBox_CLASS}",t "$(deleteAppData)",i${__NSD_CheckBox_STYLE},i 0,i 100,i 400, i 25,i$1,i0,i0,i0)i.s'
    ${EndIf}
    Pop $DeleteAppDataCheckbox
    SendMessage $HWNDPARENT ${WM_GETFONT} 0 0 $1
    SendMessage $DeleteAppDataCheckbox ${WM_SETFONT} $1 1
FunctionEnd
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE un.ConfirmLeave
Function un.ConfirmLeave
    SendMessage $DeleteAppDataCheckbox ${BM_GETCHECK} 0 0 $DeleteAppDataCheckboxState
FunctionEnd
{{/if}}
Function un.SkipPageIfPassive
  ${If} $PassiveMode == 1
    Abort
  ${EndIf}
FunctionEnd
!undef MUI_PAGE_CUSTOMFUNCTION_PRE
!define MUI_PAGE_CUSTOMFUNCTION_PRE un.SkipPageIfPassive
!insertmacro MUI_UNPAGE_CONFIRM

; 2. Uninstalling Page
!insertmacro MUI_UNPAGE_INSTFILES

;Languages
{{#each languages}}
!insertmacro MUI_LANGUAGE "{{this}}"
{{/each}}
!insertmacro MUI_RESERVEFILE_LANGDLL
{{#each language_files}}
  !include "{{this}}"
{{/each}}

!macro SetContext
  !if "${INSTALLMODE}" == "currentUser"
    SetShellVarContext current
  !else if "${INSTALLMODE}" == "perMachine"
    SetShellVarContext all
  !endif

  ${If} ${RunningX64}
    !if "${ARCH}" == "x64"
      SetRegView 64
    !else if "${ARCH}" == "arm64"
      SetRegView 64
    !else
      SetRegView 32
    !endif
  ${EndIf}
!macroend

Function .onInit
  ${GetOptions} $CMDLINE "/P" $PassiveMode
  IfErrors +2 0
    StrCpy $PassiveMode 1

  !if "${DISPLAYLANGUAGESELECTOR}" == "true"
    !insertmacro MUI_LANGDLL_DISPLAY
  !endif

  !insertmacro SetContext

  ${If} $INSTDIR == ""
    ; Set default install location
    !if "${INSTALLMODE}" == "perMachine"
      ${If} ${RunningX64}
        !if "${ARCH}" == "x64"
          StrCpy $INSTDIR "$PROGRAMFILES64\${PRODUCTNAME}"
        !else if "${ARCH}" == "arm64"
          StrCpy $INSTDIR "$PROGRAMFILES64\${PRODUCTNAME}"
        !else
          StrCpy $INSTDIR "$PROGRAMFILES\${PRODUCTNAME}"
        !endif
      ${Else}
        StrCpy $INSTDIR "$PROGRAMFILES\${PRODUCTNAME}"
      ${EndIf}
    !else if "${INSTALLMODE}" == "currentUser"
      StrCpy $INSTDIR "$LOCALAPPDATA\${PRODUCTNAME}"
    !endif

    Call RestorePreviousInstallLocation
  ${EndIf}


  !if "${INSTALLMODE}" == "both"
    !insertmacro MULTIUSER_INIT
  !endif
FunctionEnd


Section EarlyChecks
  ; 所有安装模式均读取版本；已有卸载记录但缺失或无法比较版本时不猜测是否允许覆盖。
  ReadRegStr $R1 SHCTX "${UNINSTKEY}" "UninstallString"
  ${If} $R1 != ""
    ReadRegStr $R0 SHCTX "${UNINSTKEY}" "DisplayVersion"
    ; 插件把无效版本排在有效版本之前；与最小稳定版本比较可阻断空值和无效字符串。
    nsis_tauri_utils::SemverCompare $R0 "0.0.0"
    Pop $R2
    ${If} $R2 == -1
      StrCpy $R2 -1
    ${Else}
      nsis_tauri_utils::SemverCompare "${VERSION}" $R0
      Pop $R2
    ${EndIf}
    ${If} $R2 != 0
    ${AndIf} $R2 != 1
      SetDetailsView show
      DetailPrint "Installed Kerminal version '$R0' is newer than '${VERSION}' or cannot be verified."
      IfSilent early_checks_abort 0
      ${IfThen} $PassiveMode == 1 ${|} Goto early_checks_abort ${|}
      MessageBox MB_OK|MB_ICONSTOP "The installed Kerminal version ($R0) is newer than ${VERSION} or cannot be verified. Installation stopped."
      early_checks_abort:
      SetErrorLevel 1
      Abort
    ${EndIf}
  ${EndIf}
SectionEnd

; 统一检测并等待相关进程退出；非静默模式下提供“重试/取消”闭环，绝不强制结束正在运行的会话。
!macro EnsureProcessStopped LABEL_ID PROCESS_NAME WAIT_STEPS DETAIL_MSG PROMPT_MSG
  StrCpy $1 0
  kerminal_wait_${LABEL_ID}:
    nsis_tauri_utils::FindProcess "${PROCESS_NAME}"
    Pop $R0
    ${If} $R0 != 0
      Goto kerminal_done_${LABEL_ID}
    ${EndIf}
    ${If} $1 >= ${WAIT_STEPS}
      SetDetailsView show
      DetailPrint "${DETAIL_MSG}"
      IfSilent kerminal_abort_${LABEL_ID} 0
      ${IfThen} $PassiveMode == 1 ${|} Goto kerminal_abort_${LABEL_ID} ${|}
      MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "${PROMPT_MSG}" /SD IDCANCEL IDRETRY kerminal_retry_${LABEL_ID}
      Goto kerminal_abort_${LABEL_ID}
      kerminal_retry_${LABEL_ID}:
        DetailPrint "Retrying check for ${PROCESS_NAME}..."
        IntOp $1 ${WAIT_STEPS} - 4
        Goto kerminal_wait_${LABEL_ID}
      kerminal_abort_${LABEL_ID}:
        DetailPrint "Setup cancelled while ${PROCESS_NAME} was still running. Your existing installation has not been changed."
        SetErrorLevel 1
        Abort
    ${EndIf}
    Sleep 500
    IntOp $1 $1 + 1
    Goto kerminal_wait_${LABEL_ID}
  kerminal_done_${LABEL_ID}:
!macroend

!macro CheckMainAppRunning SCOPE MAIN_WAIT_STEPS
  !insertmacro EnsureProcessStopped "${SCOPE}_main" "${MAINBINARYNAME}.exe" ${MAIN_WAIT_STEPS} \
    "${MAINBINARYNAME}.exe is still running. Close all Kerminal windows before continuing." \
    "Kerminal (${MAINBINARYNAME}.exe) is still running.$\r$\n$\r$\nPlease close all Kerminal windows, then click Retry to continue, or Cancel to abort without changing your existing installation."
!macroend

!macro CheckHelperAppsRunning SCOPE
  !insertmacro EnsureProcessStopped "${SCOPE}_mcp" "kerminal-mcp.exe" 10 \
    "kerminal-mcp.exe is still running (often started by external AI/MCP clients or background shells)." \
    "Background MCP helper (kerminal-mcp.exe) is still running.$\r$\n$\r$\nUninstall requires stopping it first. Please close external AI/MCP clients (such as Claude Code, Codex, or Cursor) or stop kerminal-mcp.exe, then click Retry to continue, or Cancel to abort without changing your existing installation."
  !insertmacro EnsureProcessStopped "${SCOPE}_plugin" "kerminal-plugin.exe" 10 \
    "kerminal-plugin.exe is still running. Close any running plugin CLI process before continuing." \
    "Kerminal plugin CLI (kerminal-plugin.exe) is still running.$\r$\n$\r$\nPlease close any running kerminal-plugin.exe process, then click Retry to continue, or Cancel to abort without changing your existing installation."
!macroend

; 尽力清理历次热替换遗留且已释放锁的旧辅助二进制与空目录，仍在运行的文件静默保留待下次清理。
!macro CleanupStaleBinaries
  Delete "$INSTDIR\.stale\*.old"
  RMDir "$INSTDIR\.stale"
!macroend

Var StagedMcpOld
Var StagedPluginOld

; 将已暂存到 .stale 的旧辅助二进制改回原位；仅在安装失败中止前调用，确保不留下半安装状态。
!macro RollbackStagedHelperBinary STAGED_PATH_VAR FILENAME
  ${If} ${STAGED_PATH_VAR} != ""
    ; 只有暂存了原文件才删除可能已部分落盘的替换文件，再把原文件改回原位。
    Delete "$INSTDIR\${FILENAME}"
    ClearErrors
    Rename "${STAGED_PATH_VAR}" "$INSTDIR\${FILENAME}"
    ${If} ${Errors}
      DetailPrint "Failed to restore ${FILENAME} from ${STAGED_PATH_VAR}; the previous version remains in .stale."
    ${Else}
      DetailPrint "Restored ${FILENAME} after staging rollback."
      StrCpy ${STAGED_PATH_VAR} ""
    ${EndIf}
  ${EndIf}
!macroend

!macro RollbackStagedHelperBinaries
  !insertmacro RollbackStagedHelperBinary $StagedMcpOld "kerminal-mcp.exe"
  !insertmacro RollbackStagedHelperBinary $StagedPluginOld "kerminal-plugin.exe"
!macroend

; 所有替换二进制落盘并通过检查后才登记重启删除，保证中途失败时可以完整回滚旧文件。
!macro FinalizeStagedHelperBinary STAGED_PATH_VAR
  ${If} ${STAGED_PATH_VAR} != ""
    Delete /REBOOTOK "${STAGED_PATH_VAR}"
    ; 提交点之后清空暂存标记，避免后续安装失败误触发回滚。
    StrCpy ${STAGED_PATH_VAR} ""
  ${EndIf}
!macroend

!macro FinalizeStagedHelperBinaries
  !insertmacro FinalizeStagedHelperBinary $StagedMcpOld
  !insertmacro FinalizeStagedHelperBinary $StagedPluginOld
!macroend

; 支持在外部 MCP/插件客户端持续运行期间无中断更新：若辅助二进制当前被占用，原子重命名到同卷 .stale
; 目录腾出原路径供新版直接写入；已连接的 MCP 会话保持在线，新建会话自动使用新版，提交后统一登记重启删除。
; 暂存后的路径记录到变量中，后续任一辅助二进制暂存失败时先回滚已改名的旧文件再中止安装。
!macro StageLockedHelperBinary LABEL_ID FILENAME STAGED_PATH_VAR
  ${If} ${FileExists} "$INSTDIR\${FILENAME}"
    SetFileAttributes "$INSTDIR\${FILENAME}" NORMAL
    kerminal_stage_try_${LABEL_ID}:
      ClearErrors
      FileOpen $R1 "$INSTDIR\${FILENAME}" a
      ${If} ${Errors}
        CreateDirectory "$INSTDIR\.stale"
        StrCpy $R2 0
        kerminal_stage_slot_${LABEL_ID}:
          ${If} ${FileExists} "$INSTDIR\.stale\${FILENAME}.$R2.old"
            Delete "$INSTDIR\.stale\${FILENAME}.$R2.old"
            ${If} ${FileExists} "$INSTDIR\.stale\${FILENAME}.$R2.old"
              IntOp $R2 $R2 + 1
              ${If} $R2 < 100
                Goto kerminal_stage_slot_${LABEL_ID}
              ${EndIf}
            ${EndIf}
          ${EndIf}
          ClearErrors
          Rename "$INSTDIR\${FILENAME}" "$INSTDIR\.stale\${FILENAME}.$R2.old"
          ${If} ${Errors}
            SetDetailsView show
            DetailPrint "Cannot replace locked ${FILENAME} (in-place staging failed)."
            IfSilent kerminal_stage_abort_${LABEL_ID} 0
            ${IfThen} $PassiveMode == 1 ${|} Goto kerminal_stage_abort_${LABEL_ID} ${|}
            MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "Unable to replace ${FILENAME} while it is in use.$\r$\n$\r$\nPlease close external AI/MCP clients or stop ${FILENAME}, then click Retry to continue, or Cancel to abort without changing your existing installation." /SD IDCANCEL IDRETRY kerminal_stage_retry_${LABEL_ID}
            Goto kerminal_stage_abort_${LABEL_ID}
            kerminal_stage_retry_${LABEL_ID}:
              DetailPrint "Retrying replacement for ${FILENAME}..."
              Sleep 500
              Goto kerminal_stage_try_${LABEL_ID}
            kerminal_stage_abort_${LABEL_ID}:
              !insertmacro RollbackStagedHelperBinaries
              DetailPrint "Setup cancelled because ${FILENAME} could not be replaced. Your existing installation has not been changed."
              SetErrorLevel 1
              Abort
          ${Else}
            StrCpy ${STAGED_PATH_VAR} "$INSTDIR\.stale\${FILENAME}.$R2.old"
            DetailPrint "Staged active ${FILENAME} for seamless update; running sessions continue uninterrupted."
          ${EndIf}
      ${Else}
        FileClose $R1
      ${EndIf}
  ${EndIf}
!macroend

{{#if preinstall_section}}
{{unescape_newlines preinstall_section}}
{{/if}}

Section Install
  SetOutPath $INSTDIR

  !insertmacro CheckMainAppRunning "install" 10
  StrCpy $StagedMcpOld ""
  StrCpy $StagedPluginOld ""
  !insertmacro CleanupStaleBinaries
  !insertmacro StageLockedHelperBinary "mcp" "kerminal-mcp.exe" $StagedMcpOld
  !insertmacro StageLockedHelperBinary "plugin" "kerminal-plugin.exe" $StagedPluginOld

  ; 先提取并校验主程序；失败时回滚已暂存辅助程序后中止，绝不留下缺失替换文件的半安装状态。
  ClearErrors
  File "${MAINBINARYSRCPATH}"
  ${If} ${Errors}
    !insertmacro RollbackStagedHelperBinaries
    DetailPrint "Failed to extract ${MAINBINARYNAME}.exe; staged helpers were restored."
    SetErrorLevel 1
    Abort
  ${EndIf}
  ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    DetailPrint "Verified replacement ${MAINBINARYNAME}.exe."
  ${Else}
    !insertmacro RollbackStagedHelperBinaries
    DetailPrint "${MAINBINARYNAME}.exe is missing after extraction; staged helpers were restored."
    SetErrorLevel 1
    Abort
  ${EndIf}

  ; 所有外部辅助二进制必须先于资源完成提取并存在，才能提交热替换。
  {{#each binaries}}
    ClearErrors
    File /a "/oname={{this}}" "{{@key}}"
    ${If} ${Errors}
      !insertmacro RollbackStagedHelperBinaries
      DetailPrint "Failed to extract {{this}}; staged helpers were restored."
      SetErrorLevel 1
      Abort
    ${EndIf}
    ${If} ${FileExists} "$INSTDIR\\{{this}}"
      DetailPrint "Verified replacement {{this}}."
    ${Else}
      !insertmacro RollbackStagedHelperBinaries
      DetailPrint "{{this}} is missing after extraction; staged helpers were restored."
      SetErrorLevel 1
      Abort
    ${EndIf}
  {{/each}}

  ; 所有替换二进制已落盘并通过存在性检查，才登记旧辅助程序的重启删除。
  !insertmacro FinalizeStagedHelperBinaries

  ; Create resources directory structure
  {{#each resources_dirs}}
    CreateDirectory "$INSTDIR\\{{this}}"
  {{/each}}

  ; Copy resources
  {{#each resources}}
    File /a "/oname={{this}}" "{{@key}}"
  {{/each}}

  ; Create file associations
  {{#each file_associations as |association| ~}}
    {{#each association.extensions as |ext| ~}}
       !insertmacro APP_ASSOCIATE "{{ext}}" "{{or association.name ext}}" "{{association-description association.description ext}}" "$INSTDIR\${MAINBINARYNAME}.exe,0" "Open with ${PRODUCTNAME}" "$INSTDIR\${MAINBINARYNAME}.exe $\"%1$\""
    {{/each}}
  {{/each}}

  ; Register deep links
  {{#each deep_link_protocols as |protocol| ~}}
    WriteRegStr SHCTX "Software\Classes\\{{protocol}}" "URL Protocol" ""
    WriteRegStr SHCTX "Software\Classes\\{{protocol}}" "" "URL:${BUNDLEID} protocol"
    WriteRegStr SHCTX "Software\Classes\\{{protocol}}\DefaultIcon" "" "$\"$INSTDIR\${MAINBINARYNAME}.exe$\",0"
    WriteRegStr SHCTX "Software\Classes\\{{protocol}}\shell\open\command" "" "$\"$INSTDIR\${MAINBINARYNAME}.exe$\" $\"%1$\""
  {{/each}}

  ; Create uninstaller
  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; Save $INSTDIR in registry for future installations
  WriteRegStr SHCTX "${MANUPRODUCTKEY}" "" $INSTDIR

  !if "${INSTALLMODE}" == "both"
    ; Save install mode to be selected by default for the next installation such as updating
    ; or when uninstalling
    WriteRegStr SHCTX "${UNINSTKEY}" $MultiUser.InstallMode 1
  !endif

  ; Registry information for add/remove programs
  WriteRegStr SHCTX "${UNINSTKEY}" "DisplayName" "${PRODUCTNAME}"
  WriteRegStr SHCTX "${UNINSTKEY}" "DisplayIcon" "$\"$INSTDIR\${MAINBINARYNAME}.exe$\""
  WriteRegStr SHCTX "${UNINSTKEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr SHCTX "${UNINSTKEY}" "Publisher" "${MANUFACTURER}"
  WriteRegStr SHCTX "${UNINSTKEY}" "InstallLocation" "$\"$INSTDIR$\""
  WriteRegStr SHCTX "${UNINSTKEY}" "UninstallString" "$\"$INSTDIR\uninstall.exe$\""
  WriteRegDWORD SHCTX "${UNINSTKEY}" "NoModify" "1"
  WriteRegDWORD SHCTX "${UNINSTKEY}" "NoRepair" "1"
  WriteRegDWORD SHCTX "${UNINSTKEY}" "EstimatedSize" "${ESTIMATEDSIZE}"

  ; Create start menu shortcut (GUI)
  !insertmacro MUI_STARTMENU_WRITE_BEGIN Application
    Call CreateStartMenuShortcut
  !insertmacro MUI_STARTMENU_WRITE_END

  ; Create shortcuts for silent and passive installers, which
  ; can be disabled by passing `/NS` flag
  ; GUI installer has buttons for users to control creating them
  IfSilent check_ns_flag 0
  ${IfThen} $PassiveMode == 1 ${|} Goto check_ns_flag ${|}
  Goto shortcuts_done
  check_ns_flag:
    ${GetOptions} $CMDLINE "/NS" $R0
    IfErrors 0 shortcuts_done
      Call CreateDesktopShortcut
      Call CreateStartMenuShortcut
  shortcuts_done:

  ; Auto close this page for passive mode
  ${IfThen} $PassiveMode == 1 ${|} SetAutoClose true ${|}
SectionEnd

Function .onInstFailed
  ; 提交前取消或失败时回滚已暂存的旧辅助程序；Finalize 已清空标记，提交后不会误回滚。
  !insertmacro RollbackStagedHelperBinaries
FunctionEnd

Function .onInstSuccess
  ; Check for `/R` flag only in silent and passive installers because
  ; GUI installer has a toggle for the user to (re)start the app
  IfSilent check_r_flag 0
  ${IfThen} $PassiveMode == 1 ${|} Goto check_r_flag ${|}
  Goto run_done
  check_r_flag:
    ${GetOptions} $CMDLINE "/R" $R0
    IfErrors run_done 0
      Exec '"$INSTDIR\${MAINBINARYNAME}.exe"'
  run_done:
FunctionEnd

Function un.onInit
  ${GetOptions} $CMDLINE "/P" $PassiveMode
  IfErrors +2 0
    StrCpy $PassiveMode 1

  !insertmacro SetContext

  !if "${INSTALLMODE}" == "both"
    !insertmacro MULTIUSER_UNINIT
  !endif

  !insertmacro MUI_UNGETLANGUAGE
FunctionEnd

Section Uninstall
  !insertmacro CheckMainAppRunning "uninstall" 10
  !insertmacro CheckHelperAppsRunning "uninstall"

  ; Delete the app directory and its content from disk
  ; Copy main executable
  Delete "$INSTDIR\${MAINBINARYNAME}.exe"

  ; Delete resources
  {{#each resources}}
    Delete "$INSTDIR\\{{this}}"
  {{/each}}

  ; Delete external binaries
  {{#each binaries}}
    Delete "$INSTDIR\\{{this}}"
  {{/each}}

  ; Delete app associations
  {{#each file_associations as |association| ~}}
    {{#each association.ext as |ext| ~}}
      !insertmacro APP_UNASSOCIATE "{{ext}}" "{{or association.name ext}}"
    {{/each}}
  {{/each}}

  ; Delete deep links
  {{#each deep_link_protocols as |protocol| ~}}
    ReadRegStr $R7 SHCTX "Software\Classes\\{{protocol}}\shell\open\command" ""
    ; 注册值在运行时确定；只有命令仍指向本安装目录才删除，避免影响后来接管协议的安装。
    ${If} $R7 == "$\"$INSTDIR\${MAINBINARYNAME}.exe$\" $\"%1$\""
      DeleteRegKey SHCTX "Software\Classes\\{{protocol}}"
    ${EndIf}
  {{/each}}

  ; Delete uninstaller
  Delete "$INSTDIR\uninstall.exe"

  {{#each resources_dirs}}
  RMDir /REBOOTOK "$INSTDIR\\{{this}}"
  {{/each}}
  Delete /REBOOTOK "$INSTDIR\.stale\*.old"
  RMDir /REBOOTOK "$INSTDIR\.stale"
  RMDir "$INSTDIR"

  ; Remove start menu shortcut
  !insertmacro MUI_STARTMENU_GETFOLDER Application $AppStartMenuFolder
  Delete "$SMPROGRAMS\$AppStartMenuFolder\${PRODUCTNAME}.lnk"
  RMDir "$SMPROGRAMS\$AppStartMenuFolder"

  ; Remove desktop shortcuts
  Delete "$DESKTOP\${PRODUCTNAME}.lnk"

  ; Remove registry information for add/remove programs
  !if "${INSTALLMODE}" == "both"
    DeleteRegKey SHCTX "${UNINSTKEY}"
  !else if "${INSTALLMODE}" == "perMachine"
    DeleteRegKey HKLM "${UNINSTKEY}"
  !else
    DeleteRegKey HKCU "${UNINSTKEY}"
  !endif

  DeleteRegValue HKCU "${MANUPRODUCTKEY}" "Installer Language"

  ; Delete app data
  {{#if appdata_paths}}
  ${If} $DeleteAppDataCheckboxState == 1
      SetShellVarContext current
      {{#each appdata_paths}}
      RmDir /r "{{unescape_dollar_sign this}}"
      {{/each}}
  ${EndIf}
  {{/if}}

  ${GetOptions} $CMDLINE "/P" $R0
  IfErrors +2 0
    SetAutoClose true
SectionEnd

Function RestorePreviousInstallLocation
  ReadRegStr $4 SHCTX "${MANUPRODUCTKEY}" ""
  StrCmp $4 "" +2 0
    StrCpy $INSTDIR $4
FunctionEnd

Function SkipIfPassive
  ${IfThen} $PassiveMode == 1  ${|} Abort ${|}
FunctionEnd

Function CreateDesktopShortcut
  CreateShortcut "$DESKTOP\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
  ApplicationID::Set "$DESKTOP\${PRODUCTNAME}.lnk" "${IDENTIFIER}"
FunctionEnd

Function CreateStartMenuShortcut
  CreateDirectory "$SMPROGRAMS\$AppStartMenuFolder"
  CreateShortcut "$SMPROGRAMS\$AppStartMenuFolder\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
  ApplicationID::Set "$SMPROGRAMS\$AppStartMenuFolder\${PRODUCTNAME}.lnk" "${IDENTIFIER}"
FunctionEnd
