#define AppName "ibis"
#define AppExeName "ibis.exe"
#define AppPublisher "ibis"
#ifndef VcRuntimeVersion
  #error VcRuntimeVersion must be supplied by build-installer.ps1
#endif
#ifndef AppVersion
#define AppVersion "1.0.0"
#endif
#ifndef AppSourceDir
#define AppSourceDir "..\..\target\release"
#endif
#ifndef AppOutputDir
#define AppOutputDir "..\..\target\release"
#endif
#ifndef AppOutputBaseFilename
#define AppOutputBaseFilename "ibis-" + AppVersion + "-Setup"
#endif

[Setup]
AppId={{C6A40D2B-8F1B-4B69-AB46-580BBEB680CD}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher={#AppPublisher}
AppVerName={#AppName} {#AppVersion}
DefaultDirName={commonpf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
AllowNoIcons=yes
OutputDir={#AppOutputDir}
OutputBaseFilename={#AppOutputBaseFilename}
SetupIconFile=..\..\ui\assets\appicon.ico
UninstallDisplayIcon={app}\appicon.ico
Compression=lzma2
SolidCompression=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
UsedUserAreasWarning=no
WizardStyle=modern
MinVersion=10.0
CloseApplications=yes

[Tasks]
Name: "startmenuicon"; Description: "Create a Start Menu shortcut"; GroupDescription: "Shortcuts:"; Flags: checkedonce
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "Shortcuts:"; Flags: unchecked

[Files]
Source: "{#AppSourceDir}\prerequisites\vc_redist.x64.exe"; Flags: dontcopy
Source: "{#AppSourceDir}\{#AppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#AppSourceDir}\*.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#AppSourceDir}\appicon.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#AppSourceDir}\README.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#AppSourceDir}\licenses\*"; DestDir: "{app}\licenses"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#AppSourceDir}\tools\*"; DestDir: "{app}\tools"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#AppSourceDir}\plugins\*"; DestDir: "{app}\plugins"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#AppSourceDir}\runtime-manifest.json"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExeName}"; WorkingDir: "{app}"; IconFilename: "{app}\appicon.ico"; Tasks: startmenuicon
Name: "{group}\Uninstall {#AppName}"; Filename: "{uninstallexe}"; Tasks: startmenuicon
Name: "{commondesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; WorkingDir: "{app}"; IconFilename: "{app}\appicon.ico"; Tasks: desktopicon

[InstallDelete]
; These directories contain only Ibis-owned runtime files, never user settings.
Type: filesandordirs; Name: "{app}\tools"; Check: CleanOwnedRuntime
Type: filesandordirs; Name: "{app}\plugins"; Check: CleanOwnedRuntime
Type: filesandordirs; Name: "{app}\licenses"; Check: CleanOwnedRuntime

[Run]
Filename: "{app}\{#AppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(AppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent runasoriginaluser; Check: CanLaunch

[Code]
var
  RuntimeRestart: Boolean;
  OwnedUpgrade: Boolean;

function RegisteredAtTarget(RootKey: Integer): Boolean;
var
  Location: String;
begin
  Result := RegQueryStringValue(RootKey,
    'SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{C6A40D2B-8F1B-4B69-AB46-580BBEB680CD}_is1',
    'InstallLocation', Location);
  if Result then
    Result := CompareText(AddBackslash(ExpandFileName(Location)),
      AddBackslash(ExpandFileName(ExpandConstant('{app}')))) = 0;
end;

function TargetHasFiles: Boolean;
var
  Entry: TFindRec;
begin
  Result := False;
  if FindFirst(ExpandConstant('{app}\*'), Entry) then
  begin
    try
      repeat
        if (Entry.Name <> '.') and (Entry.Name <> '..') then
        begin
          Result := True;
          break;
        end;
      until not FindNext(Entry);
    finally
      FindClose(Entry);
    end;
  end;
end;

function CleanOwnedRuntime: Boolean;
begin
  { Captured before installation; newly copied files cannot establish ownership. }
  Result := OwnedUpgrade;
end;

function RuntimeInstalledIn(RootKey: Integer): Boolean;
var
  Installed: Cardinal;
  Version: String;
  CurrentVersion, RequiredVersion: Int64;
begin
  Result := False;
  if RegQueryDWordValue(RootKey, 'SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64', 'Installed', Installed)
    and (Installed = 1)
    and RegQueryStringValue(RootKey, 'SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64', 'Version', Version) then
  begin
    if (Length(Version) > 0) and (Version[1] = 'v') then Delete(Version, 1, 1);
    if StrToVersion(Version, CurrentVersion) and StrToVersion('{#VcRuntimeVersion}', RequiredVersion) then
      Result := ComparePackedVersion(CurrentVersion, RequiredVersion) >= 0;
  end;
end;

function RuntimeInstalled: Boolean;
begin
  Result := RuntimeInstalledIn(HKLM64) or RuntimeInstalledIn(HKLM32);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ExitCode: Integer;
begin
  Result := '';
  OwnedUpgrade := FileExists(ExpandConstant('{app}\unins000.dat')) and
    (RegisteredAtTarget(HKLM64) or RegisteredAtTarget(HKLM32));
  if TargetHasFiles and not OwnedUpgrade then
  begin
    Result := 'This folder contains files and is not a registered Ibis installation. Choose a new or empty folder.';
    exit;
  end;
  if RuntimeInstalled then exit;
  ExtractTemporaryFile('vc_redist.x64.exe');
  if not Exec(ExpandConstant('{tmp}\vc_redist.x64.exe'), '/install /quiet /norestart', '', SW_HIDE, ewWaitUntilTerminated, ExitCode) then
  begin
    Result := 'Could not start the Microsoft Visual C++ runtime installer.';
    exit;
  end;
  if (ExitCode = 3010) or (ExitCode = 1641) then
    RuntimeRestart := True
  else if (ExitCode <> 0) and not ((ExitCode = 1638) and RuntimeInstalled) then
    Result := Format('Microsoft Visual C++ runtime installation failed (exit %d). Restart Windows and try again.', [ExitCode]);
end;

function NeedRestart: Boolean;
begin
  Result := RuntimeRestart;
end;

function CanLaunch: Boolean;
begin
  Result := not RuntimeRestart;
end;

