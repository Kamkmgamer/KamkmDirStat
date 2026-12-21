; Inno Setup script for the Windows installer.
;
; Build from the repository root, after building KamkmDirStat.exe there:
;   iscc /DAppVersion=1.2.3 packaging\windows\KamkmDirStat.iss
; The installer is written to dist\KamkmDirStat-windows-x64-setup.exe.

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
; The built app and the output folder, relative to the repository root unless absolute.
#ifndef AppExeSource
  #define AppExeSource "KamkmDirStat.exe"
#endif
#ifndef OutputFolder
  #define OutputFolder "dist"
#endif

#define AppName "KamkmDirStat"
#define AppExe "KamkmDirStat.exe"
#define AppURL "https://github.com/Kamkmgamer/KamkmDirStat"
; The running app holds this mutex (rune-app/src/shell), so setup can tell when it is running.
#define AppMutex "Local\KamkmDirStat.App"
; The background indexer's Windows service name (rune-app/src/backend/driveindex).
#define IndexService "KamkmDirStatIndex"

[Setup]
; Never change AppId: it is how a newer installer finds and replaces an older install.
AppId={{6B0F5C2E-8C1D-4E4B-9C7A-3D52A1F0B7E4}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=Kamkmgamer
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}/issues
AppUpdatesURL={#AppURL}/releases
VersionInfoVersion={#AppVersion}
VersionInfoProductName={#AppName}
VersionInfoDescription={#AppName} Setup
SourceDir=..\..
OutputDir={#OutputFolder}
OutputBaseFilename=KamkmDirStat-windows-x64-setup
SetupIconFile=winres\icon.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
WizardStyle=modern
WizardSizePercent=110
Compression=lzma2/ultra64
SolidCompression=yes
; The app is built for x64; Windows 11 on ARM runs it through emulation.
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
; Installs for the current user without asking for administrator rights by default. The wizard
; offers to install for all users instead, which asks for approval.
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog commandline
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
AppMutex={#AppMutex}
CloseApplications=yes
RestartApplications=no
ChangesAssociations=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
english.RemoveIndexer=The background indexer is set up on this PC. Remove it too?%n%nWindows will ask for administrator approval. If you keep it, it goes on indexing drives until you remove it from another copy of KamkmDirStat.
english.RemoveIndexerFailed=The background indexer could not be removed (%1). Remove it from KamkmDirStat, or run "KamkmDirStat.exe --uninstall-index-service" as administrator.
english.RemoveUserData=Also delete your KamkmDirStat settings, history, saved scans and drive indexes?%n%nChoose No to keep them for a later install.

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#AppExeSource}"; DestDir: "{app}"; DestName: "{#AppExe}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"; Comment: "Disk usage and activity, on this PC or over SSH"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent runasoriginaluser

[Code]
procedure RemoveIndexService();
var
  Code: Integer;
begin
  if not RegKeyExists(HKLM, 'SYSTEM\CurrentControlSet\Services\{#IndexService}') then
    exit;
  if UninstallSilent() then
    exit;
  if MsgBox(CustomMessage('RemoveIndexer'), mbConfirmation, MB_YESNO) <> IDYES then
    exit;
  // The app removes the service, its copy in Program Files and its indexes. ShellExec gives no
  // exit code, so whether the service is still registered tells if it worked.
  if not ShellExec('runas', ExpandConstant('{app}\{#AppExe}'), '--uninstall-index-service', '', SW_HIDE, ewWaitUntilTerminated, Code) then
  begin
    if Code <> 1223 then // 1223: the approval prompt was declined
      MsgBox(FmtMessage(CustomMessage('RemoveIndexerFailed'), [IntToStr(Code)]), mbError, MB_OK);
  end
  else if RegKeyExists(HKLM, 'SYSTEM\CurrentControlSet\Services\{#IndexService}') then
    MsgBox(FmtMessage(CustomMessage('RemoveIndexerFailed'), ['service still registered']), mbError, MB_OK);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  StartupCommand: String;
  ExpectedCmd: String;
begin
  case CurUninstallStep of
    usUninstall:
      RemoveIndexService();
    usPostUninstall:
      begin
        ExpectedCmd := ExpandConstant('"{app}\{#AppExe}"');
        if RegQueryStringValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', '{#AppName}', StartupCommand)
          and ((CompareText(StartupCommand, ExpectedCmd) = 0)
            or (CompareText(Copy(StartupCommand, 1, Length(ExpectedCmd) + 1), ExpectedCmd + ' ') = 0)) then
        begin
          RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', '{#AppName}');
          RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run', '{#AppName}');
        end;
        if not UninstallSilent() and (MsgBox(CustomMessage('RemoveUserData'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES) then
        begin
          DelTree(ExpandConstant('{userappdata}\{#AppName}'), True, True, True);
          DelTree(ExpandConstant('{localappdata}\{#AppName}'), True, True, True);
        end;
      end;
  end;
end;
