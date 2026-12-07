; electron-builder 26.18.0 calls this hook for both install and uninstall,
; replacing its default process termination. Read one system-wide Toolhelp
; snapshot. These exact names cover the packaged app, its Rust sidecar, and the
; original PyInstaller executable; identical names from other directories also
; block intentionally. A renamed executable is outside this narrow contract.
; This is a passive snapshot, not a lock against later process starts.
;
; NSIS' Unicode Windows stub is 32-bit. The PROCESSENTRY32W size and layout
; below (9 DWORD/pointer fields followed by WCHAR[260]) match the builder's
; own templates/nsis/include/getProcessInfo.nsh. TH32CS_SNAPPROCESS includes
; 32/64-bit processes in all sessions, without opening their images.
!include "${__FILEDIR__}\uninstall-data.nsh"

; The assisted template skips CHECK_APP_RUNNING in its elevated inner process.
; A mandatory section declared in customHeader executes before its install
; section in both processes and after the interactive directory page.
!macro customHeader
  !ifndef BUILD_UNINSTALLER
    Section "-Jingchen preflight"
      SectionIn RO
      ; Match installer.nsi's later silent per-machine target selection before
      ; checking the directory, including when both installation scopes exist.
      ${If} $hasPerMachineInstallation == "1"
      ${AndIf} ${Silent}
        !insertmacro setInstallModePerAllUsers
      ${EndIf}
      !insertmacro customCheckAppRunning
      !insertmacro jcCheckPreviousUninstallers
    SectionEnd
  !endif
!macroend

!macro customCheckAppRunning
  Push $0
  Push $1
  Push $2
  Push $3
  Push $4
  Push $5
  Push $6
  Push $7
  Push $8
  Push $9

  StrCpy $0 "-1"
  StrCpy $1 0
  StrCpy $6 0
  StrCpy $8 0
  StrCpy $9 "无法可靠检查运行状态，已取消操作。请先安全关闭录音程序，再重试。"
  System::Call 'kernel32::GetCurrentProcessId()i.r8'
  StrCmp $8 0 jc_guard_refuse

  ; INVALID_HANDLE_VALUE (-1) and NULL are both treated as failures.
  System::Call 'kernel32::CreateToolhelp32Snapshot(i 2, i 0)p.r0'
  StrCmp $0 "-1" jc_guard_refuse
  StrCmp $0 0 jc_guard_refuse

  System::Alloc 556
  Pop $1
  StrCmp $1 0 jc_guard_refuse
  StrCmp $1 "error" 0 +3
    StrCpy $1 0
    Goto jc_guard_refuse
  System::Call "*$1(i 556)"

  ; A missing or failed first entry is not evidence of a safe empty snapshot.
  StrCpy $2 0
  System::Call 'kernel32::Process32FirstW(p r0, p r1)i.r2?e'
  Pop $4
  StrCmp $2 1 jc_guard_entry jc_guard_refuse

  jc_guard_entry:
    IntOp $6 $6 + 1
    IntCmp $6 65536 jc_guard_refuse 0 jc_guard_refuse
    ; PID at offset 8; szExeFile at offset 36, buffer length MAX_PATH.
    StrCpy $2 0
    StrCpy $3 ""
    System::Call "*$1(i,i,i.r2,i,i,i,i,i,i,&w260.r3)"
    StrCmp $2 $8 jc_guard_next
    StrCmp $3 "" jc_guard_refuse

    StrCpy $7 "${PRODUCT_FILENAME}.exe"
    StrCpy $5 0
    System::Call 'kernel32::CompareStringOrdinal(w r3,i -1,w r7,i -1,i 1)i.r5'
    StrCmp $5 2 jc_guard_busy
    StrCmp $5 1 +2
    StrCmp $5 3 +1 jc_guard_refuse

    StrCpy $7 "jingchen-backend.exe"
    StrCpy $5 0
    System::Call 'kernel32::CompareStringOrdinal(w r3,i -1,w r7,i -1,i 1)i.r5'
    StrCmp $5 2 jc_guard_busy
    StrCmp $5 1 +2
    StrCmp $5 3 +1 jc_guard_refuse

    StrCpy $7 "精成电机.exe"
    StrCpy $5 0
    System::Call 'kernel32::CompareStringOrdinal(w r3,i -1,w r7,i -1,i 1)i.r5'
    StrCmp $5 2 jc_guard_busy
    StrCmp $5 1 +2
    StrCmp $5 3 +1 jc_guard_refuse

    StrCpy $7 "精诚电机声学检测系统.exe"
    StrCpy $5 0
    System::Call 'kernel32::CompareStringOrdinal(w r3,i -1,w r7,i -1,i 1)i.r5'
    StrCmp $5 2 jc_guard_busy
    StrCmp $5 1 +2
    StrCmp $5 3 +1 jc_guard_refuse

  jc_guard_next:
    ; The System plugin's ?e captures GetLastError immediately after the call.
    StrCpy $2 0
    System::Call 'kernel32::Process32NextW(p r0, p r1)i.r2?e'
    Pop $4
    StrCmp $2 1 jc_guard_entry
    StrCmp $2 0 0 jc_guard_refuse
    ; ERROR_NO_MORE_FILES (18) is the only successful enumeration terminator.
    StrCmp $4 18 jc_guard_complete jc_guard_refuse

  jc_guard_busy:
    StrCpy $9 "检测到录音程序或后台仍在运行。请先在程序中安全退出，再重新安装或卸载。"
    Goto jc_guard_refuse

  jc_guard_complete:
    System::Free $1
    StrCpy $1 0
    StrCpy $5 0
    System::Call 'kernel32::CloseHandle(p r0)i.r5'
    StrCpy $0 "-1"
    StrCmp $5 1 jc_guard_ok jc_guard_refuse

  jc_guard_refuse:
    StrCmp $1 0 +2
      System::Free $1
    StrCmp $0 "-1" +3
      StrCmp $0 0 +2
        System::Call 'kernel32::CloseHandle(p r0)i.r5'
    MessageBox MB_OK|MB_ICONSTOP "$9" /SD IDOK
    SetErrorLevel 2
    Quit

  jc_guard_ok:
    Pop $9
    Pop $8
    Pop $7
    Pop $6
    Pop $5
    Pop $4
    Pop $3
    Pop $2
    Pop $1
    Pop $0
    !ifndef BUILD_UNINSTALLER
      !insertmacro jcCheckInstallTarget
    !endif
!macroend
