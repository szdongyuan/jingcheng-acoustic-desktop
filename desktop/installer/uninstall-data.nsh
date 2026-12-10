!include LogicLib.nsh
!include FileFunc.nsh
!include /CHARSET=UTF8 "$%JINGCHEN_NSIS_UNINSTALL_FILES%"

; The builder later re-reads the registration and copies the named executable.
; These checks bind a previously installed safe uninstaller to its command and
; SHA-256, but are not a lock against a non-cooperating concurrent replacement.
!macro jcRejectPreviousUninstaller
  MessageBox MB_OK|MB_ICONSTOP "无法确认旧卸载器会保留录音和数据库。请先将业务数据迁移到独立目录，再处理旧安装。" /SD IDOK
  SetErrorLevel 2
  Quit
!macroend

; Only previous installations can use the pre-rename filename.
!define JC_LEGACY_UNINSTALL_FILENAME "Uninstall 精诚电机声学检测系统.exe"

; Arguments are the registered command, the recorded command and digest, the
; registered installation directory and the scope switch that builder writes.
!macro jcValidatePreviousUninstaller COMMAND RECORDED DIGEST DIRECTORY MODE
  ${If} "${DIRECTORY}" == ""
  ${OrIf} "${COMMAND}" S!= "${RECORDED}"
    !insertmacro jcRejectPreviousUninstaller
  ${EndIf}

  Push $5
  StrLen $5 "${DIGEST}"
  ${If} $5 != 64
    Pop $5
    !insertmacro jcRejectPreviousUninstaller
  ${EndIf}

  ${If} "${COMMAND}" S== '"${DIRECTORY}\${UNINSTALL_FILENAME}" ${MODE}'
    StrCpy $5 "${DIRECTORY}\${UNINSTALL_FILENAME}"
  ${ElseIf} "${COMMAND}" S== '"${DIRECTORY}\${JC_LEGACY_UNINSTALL_FILENAME}" ${MODE}'
    StrCpy $5 "${DIRECTORY}\${JC_LEGACY_UNINSTALL_FILENAME}"
  ${Else}
    Pop $5
    !insertmacro jcRejectPreviousUninstaller
  ${EndIf}
  ${StdUtils.HashFile} $5 "SHA2-256" "$5"
  ${If} $5 S!= "${DIGEST}"
    Pop $5
    !insertmacro jcRejectPreviousUninstaller
  ${EndIf}
  Pop $5
!macroend

!macro jcCheckPreviousUninstaller HIVE KEY MODE
  ReadRegStr $0 ${HIVE} "${KEY}" "UninstallString"
  ${If} $0 != ""
    ReadRegStr $1 ${HIVE} "${KEY}" "JingchenPreservesRecordingData"
    ${If} $1 S!= "1"
      !insertmacro jcRejectPreviousUninstaller
    ${EndIf}
    ReadRegStr $1 ${HIVE} "${KEY}" "JingchenUninstallCommand"
    ReadRegStr $2 ${HIVE} "${KEY}" "JingchenUninstallSHA256"
    ReadRegStr $3 ${HIVE} "${INSTALL_REGISTRY_KEY}" "InstallLocation"
    !insertmacro jcValidatePreviousUninstaller "$0" "$1" "$2" "$3" "${MODE}"
  ${EndIf}
!macroend

; Mirror the hives the builder can uninstall for the chosen scope.
!macro jcCheckPreviousUninstallers
  Push $0
  Push $1
  Push $2
  Push $3
  Push $4
  ${If} $installMode == "all"
    !insertmacro jcCheckPreviousUninstaller HKLM "${UNINSTALL_REGISTRY_KEY}" "/allusers"
    !ifdef UNINSTALL_REGISTRY_KEY_2
      !insertmacro jcCheckPreviousUninstaller HKLM "${UNINSTALL_REGISTRY_KEY_2}" "/allusers"
    !endif
  ${EndIf}
  !insertmacro jcCheckPreviousUninstaller HKCU "${UNINSTALL_REGISTRY_KEY}" "/currentuser"
  !ifdef UNINSTALL_REGISTRY_KEY_2
    !insertmacro jcCheckPreviousUninstaller HKCU "${UNINSTALL_REGISTRY_KEY_2}" "/currentuser"
  !endif
  Pop $4
  Pop $3
  Pop $2
  Pop $1
  Pop $0
!macroend

; The reference is embedded from the very same builder-generated uninstaller
; that the installer was supposed to install. Do not mark unrelated bytes safe.
!macro jcValidateNewUninstaller ACTUAL REFERENCE
  ${StdUtils.HashFile} $2 "SHA2-256" "${ACTUAL}"
  StrLen $3 $2
  ${If} $3 != 64
    !insertmacro jcRejectPreviousUninstaller
  ${EndIf}
  ${StdUtils.HashFile} $3 "SHA2-256" "${REFERENCE}"
  ${If} $2 S!= $3
    !insertmacro jcRejectPreviousUninstaller
  ${EndIf}
!macroend

; $0 is scratch; return failure in $1. Inspect and grant on the same
; handle, never resolving a potentially replaced data path for the grant.
!macro jcGrantDataDirectoryAccess
  Push $2
  Push $3
  Push $4
  Push $5
  Push $6
  Push $7
  Push $8
  StrCpy $1 1
  StrCpy $2 0 ; BY_HANDLE_FILE_INFORMATION (System::Free)
  StrCpy $4 0 ; Users SID (LocalFree)
  StrCpy $5 0 ; old DACL, owned by $6
  StrCpy $6 0 ; security descriptor (LocalFree)
  StrCpy $7 0 ; EXPLICIT_ACCESSW (System::Free)
  StrCpy $8 0 ; new DACL (LocalFree)

  ; READ_CONTROL | WRITE_DAC, share read/write/delete, OPEN_EXISTING,
  ; FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT.
  System::Call 'kernel32::CreateFileW(w "$INSTDIR\data", i 0x00060000, i 7, p 0, i 3, i 0x02200000, p 0)p.r0'
  StrCmp $0 0 jc_data_acl_cleanup
  StrCmp $0 -1 jc_data_acl_cleanup
  System::Alloc 52
  Pop $2
  ${If} $2 == "error"
    StrCpy $2 0
  ${EndIf}
  StrCmp $2 0 jc_data_acl_cleanup
  System::Call 'kernel32::GetFileInformationByHandle(p r0, p r2)i.r3'
  StrCmp $3 0 jc_data_acl_cleanup
  System::Call '*$2(i.r3)'
  IntOp $3 $3 & 0x410 ; DIRECTORY | REPARSE_POINT
  ${If} $3 <> 0x10
    Goto jc_data_acl_cleanup
  ${EndIf}

  System::Call 'advapi32::ConvertStringSidToSidW(w "S-1-5-32-545", *p .r4)i.r3'
  StrCmp $3 0 jc_data_acl_cleanup
  ; SE_FILE_OBJECT = 1, DACL_SECURITY_INFORMATION = 4.
  System::Call 'advapi32::GetSecurityInfo(p r0, i 1, i 4, p 0, p 0, *p .r5, p 0, *p .r6)i.r3'
  StrCmp $3 0 0 jc_data_acl_cleanup
  System::Alloc 32
  Pop $7
  ${If} $7 == "error"
    StrCpy $7 0
  ${EndIf}
  StrCmp $7 0 jc_data_acl_cleanup
  ; x86 EXPLICIT_ACCESSW = access mask, GRANT_ACCESS, (OI)(CI), then
  ; TRUSTEE_W (no multiple trustee, TRUSTEE_IS_SID, well-known group, SID).
  System::Call '*$7(i 0x001301BF, i 1, i 3, p 0, i 0, i 0, i 5, p r4)'
  System::Call 'advapi32::SetEntriesInAclW(i 1, p r7, p r5, *p .r8)i.r3'
  StrCmp $3 0 0 jc_data_acl_cleanup
  System::Call 'advapi32::SetSecurityInfo(p r0, i 1, i 4, p 0, p 0, p r8, p 0)i.r3'
  StrCmp $3 0 0 jc_data_acl_cleanup
  StrCpy $1 0

  jc_data_acl_cleanup:
    StrCmp $8 0 +2
      System::Call 'kernel32::LocalFree(p r8)p'
    StrCmp $7 0 +2
      System::Free $7
    StrCmp $6 0 +2
      System::Call 'kernel32::LocalFree(p r6)p'
    StrCmp $4 0 +2
      System::Call 'kernel32::LocalFree(p r4)p'
    StrCmp $2 0 +2
      System::Free $2
    StrCmp $0 -1 +3
      StrCmp $0 0 +2
        System::Call 'kernel32::CloseHandle(p r0)i'
    Pop $8
    Pop $7
    Pop $6
    Pop $5
    Pop $4
    Pop $3
    Pop $2
!macroend

; Inline in the install hook: only grant access to the app's mutable data.
!macro jcPrepareDataDirectory
  Push $0
  Push $1
  System::Call 'kernel32::GetFileAttributesW(w "$INSTDIR\data")i.r0?e'
  Pop $1
  ${If} $0 = -1
    ${If} $1 <> 2
    ${AndIf} $1 <> 3
      Goto jc_data_dir_failed
    ${EndIf}
  ${Else}
    IntOp $1 $0 & 0x410 ; DIRECTORY | REPARSE_POINT
    ${If} $1 <> 0x10
      Goto jc_data_dir_failed
    ${EndIf}
  ${EndIf}

  ClearErrors
  CreateDirectory "$INSTDIR\data"
  IfErrors jc_data_dir_failed
  System::Call 'kernel32::GetFileAttributesW(w "$INSTDIR\data")i.r0?e'
  Pop $1
  IntOp $1 $0 & 0x410
  ${If} $1 <> 0x10
    Goto jc_data_dir_failed
  ${EndIf}
  ${If} $installMode == "all"
    !insertmacro jcGrantDataDirectoryAccess
    ${If} $1 != "0"
      Goto jc_data_dir_failed
    ${EndIf}
  ${EndIf}
  Goto jc_data_dir_ok
  jc_data_dir_failed:
    Pop $1
    Pop $0
    MessageBox MB_OK|MB_ICONSTOP "无法设置数据目录写入权限。请检查安装目录中的 data 权限后重试。" /SD IDOK
    SetErrorLevel 2
    Quit
  jc_data_dir_ok:
    Pop $1
    Pop $0
!macroend

; The payload's uninstaller and builder registration already exist here.
; Publish the marker last, only after both binding values were stored.
!macro customInstall
  Push $0
  Push $1
  Push $2
  Push $3
  ReadRegStr $0 SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "UninstallString"
  ReadRegStr $3 SHELL_CONTEXT "${INSTALL_REGISTRY_KEY}" "InstallLocation"
  ${If} $3 S!= $INSTDIR
    !insertmacro jcRejectPreviousUninstaller
  ${EndIf}
  ${If} $installMode == "all"
    StrCpy $1 '"$INSTDIR\${UNINSTALL_FILENAME}" /allusers'
  ${Else}
    StrCpy $1 '"$INSTDIR\${UNINSTALL_FILENAME}" /currentuser'
  ${EndIf}
  ${If} $0 S!= $1
    !insertmacro jcRejectPreviousUninstaller
  ${EndIf}
  ClearErrors
  File "/oname=$PLUGINSDIR\jingchen-uninstaller-reference.exe" "${UNINSTALLER_OUT_FILE}"
  IfErrors jc_record_binding_failed
  !insertmacro jcValidateNewUninstaller "$INSTDIR\${UNINSTALL_FILENAME}" "$PLUGINSDIR\jingchen-uninstaller-reference.exe"
  ClearErrors
  WriteRegStr SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "JingchenUninstallCommand" "$0"
  IfErrors jc_record_binding_failed
  WriteRegStr SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "JingchenUninstallSHA256" "$2"
  IfErrors jc_record_binding_failed
  WriteRegStr SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "JingchenPreservesRecordingData" "1"
  IfErrors jc_record_binding_failed
  !insertmacro jcPrepareDataDirectory
  Pop $3
  Pop $2
  Pop $1
  Pop $0
  Goto jc_record_binding_complete
  jc_record_binding_failed:
    !insertmacro jcRejectPreviousUninstaller
  jc_record_binding_complete:
!macroend

!macro jcRequirePlainDirectory DIRECTORY
  System::Call 'kernel32::GetFileAttributesW(w "${DIRECTORY}")i.r0?e'
  Pop $1
  ${If} $0 = -1
    ; A missing directory is normal for a clean install or a prior uninstall.
    ${If} $1 <> 2
    ${AndIf} $1 <> 3
      Goto jc_unsafe_directory
    ${EndIf}
  ${Else}
    IntOp $1 $0 & 0x410 ; DIRECTORY | REPARSE_POINT
    ${If} $1 <> 0x10
      Goto jc_unsafe_directory
    ${EndIf}
  ${EndIf}
!macroend

!macro jcCheckInstallTarget
  Push $0
  Push $1
  !insertmacro jcCheckOwnedDirectories
  !insertmacro jcRequirePlainDirectory "$INSTDIR\data"
  Goto jc_directory_checked
  jc_unsafe_directory:
    MessageBox MB_OK|MB_ICONSTOP "无法确认安装目录的结构。请检查安装目录后重试。" /SD IDOK
    SetErrorLevel 2
    Quit
  jc_directory_checked:
  Pop $1
  Pop $0
!macroend

!macro jcDeleteOwnedFile FILE
  ${If} ${FileExists} "${FILE}"
    ClearErrors
    Delete "${FILE}"
    IfErrors jc_remove_failed
  ${EndIf}
!macroend

!macro customRemoveFiles
  Push $0
  Push $1
  ${GetParameters} $0
  ClearErrors
  ${GetOptions} $0 "--delete-app-data" $1
  ${IfNot} ${Errors}
    MessageBox MB_OK|MB_ICONSTOP "卸载会保留业务数据。请移除数据删除参数后重试。" /SD IDOK
    SetErrorLevel 2
    Quit
  ${EndIf}

  !insertmacro jcCheckOwnedDirectories
  SetOutPath $TEMP
  !insertmacro jcDeleteOwnedPayload
  !insertmacro jcDeleteOwnedFile "$INSTDIR\${UNINSTALL_FILENAME}"
  RMDir "$INSTDIR"
  ClearErrors ; Extra files and directories are intentionally retained.
  Pop $1
  Pop $0
  Goto jc_remove_complete

  jc_unsafe_directory:
  jc_remove_failed:
    MessageBox MB_OK|MB_ICONSTOP "无法安全清理程序文件。请关闭正在使用的文件并检查安装目录后重试。" /SD IDOK
    SetErrorLevel 2
    Quit
  jc_remove_complete:
!macroend
