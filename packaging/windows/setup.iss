#ifndef Version
  #error Version is required
#endif
#ifndef PackageDir
  #error PackageDir is required
#endif
#ifndef OutputDir
  #error OutputDir is required
#endif

[Setup]
AppId={{0DFE5C9D-E1B1-4E17-AE1C-80C6D190FEB1}
AppName=SpaceWiz
AppVersion={#Version}
AppPublisher=SpaceWiz contributors
AppPublisherURL=https://linkek.github.io/SpaceWiz/
AppSupportURL=https://github.com/Linkek/SpaceWiz/issues
AppUpdatesURL=https://github.com/Linkek/SpaceWiz/releases
DefaultDirName={localappdata}\Programs\SpaceWiz
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableWelcomePage=no
UninstallDisplayIcon={app}\spacewiz.exe
PrivilegesRequired=lowest
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
ChangesEnvironment=yes
CloseApplications=yes
RestartApplications=no
SetupIconFile=..\..\assets\spacewiz.ico
OutputDir={#OutputDir}
OutputBaseFilename=spacewiz-windows-x64-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern

[Files]
Source: "{#PackageDir}\spacewiz.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PackageDir}\spacewiz-scan.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PackageDir}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PackageDir}\THIRD-PARTY-NOTICES.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PackageDir}\COPYRIGHT-library.html"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\SpaceWiz"; Filename: "{app}\spacewiz.exe"; WorkingDir: "{app}"; AppUserModelID: "org.spacewiz.SpaceWiz"

[Run]
Filename: "{app}\spacewiz.exe"; Description: "Open SpaceWiz"; Flags: nowait postinstall skipifsilent

[Code]
const
  EnvironmentKey = 'Environment';
  InstallerKey = 'Software\SpaceWiz\Installer';
  OwnedPathEntry = 'OwnedPathEntry';
  OriginalPathAbsent = 'OriginalPathAbsent';
  NativeHKCU = $80000001;
  RegExpandSz = 2;
  PathQueryFlags = $10000006; { RRF_NOEXPAND | RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ }

function RegGetValue(RootKey: Cardinal; SubKey, ValueName: String; Flags: Cardinal;
  var ValueType: Cardinal; Data, DataSize: Cardinal): Integer;
  external 'RegGetValueW@advapi32.dll stdcall';

function WriteUserPath(UserPath: String): Boolean;
var
  ValueType: Cardinal;
begin
  if RegValueExists(HKCU, EnvironmentKey, 'Path') then begin
    Result := False;
    if RegGetValue(NativeHKCU, EnvironmentKey, 'Path', PathQueryFlags, ValueType, 0, 0) <> 0 then
      Exit;
    if ValueType = RegExpandSz then begin
      Result := RegWriteExpandStringValue(HKCU, EnvironmentKey, 'Path', UserPath);
      Exit;
    end;
  end;
  Result := RegWriteStringValue(HKCU, EnvironmentKey, 'Path', UserPath);
end;

function ComparablePath(Entry: String): String;
begin
  Entry := Trim(Entry);
  if Length(Entry) >= 2 then
    if (Entry[1] = '"') and (Entry[Length(Entry)] = '"') then
      Entry := Copy(Entry, 2, Length(Entry) - 2);
  Result := RemoveBackslashUnlessRoot(Entry);
end;

function HasPathEntry(UserPath, AppDir: String): Boolean;
var
  Entries: TArrayOfString;
  Index: Integer;
begin
  Result := True;
  Entries := StringSplit(UserPath, [';'], stExcludeEmpty);
  for Index := 0 to GetArrayLength(Entries) - 1 do
    if CompareText(ComparablePath(Entries[Index]), AppDir) = 0 then
      Exit;
  Result := False;
end;

procedure AddToUserPath;
var
  AppDir, UserPath: String;
  PathWasAbsent: Boolean;
begin
  AppDir := ExpandConstant('{app}');
  PathWasAbsent := not RegValueExists(HKCU, EnvironmentKey, 'Path');
  if not RegQueryStringValue(HKCU, EnvironmentKey, 'Path', UserPath) and not PathWasAbsent then
    RaiseException('The existing user PATH is not a readable string.');
  if HasPathEntry(UserPath, AppDir) then
    Exit;

  if UserPath <> '' then
    UserPath := UserPath + ';';
  if PathWasAbsent and
    not RegWriteDWordValue(HKCU, InstallerKey, OriginalPathAbsent, 1) then
    RaiseException('Could not record that the original user PATH was absent.');
  if not RegWriteStringValue(HKCU, InstallerKey, OwnedPathEntry, AppDir) then begin
    RegDeleteValue(HKCU, InstallerKey, OriginalPathAbsent);
    RaiseException('Could not record the SpaceWiz user PATH entry.');
  end;
  if not WriteUserPath(UserPath + AppDir) then begin
    RegDeleteValue(HKCU, InstallerKey, OwnedPathEntry);
    RegDeleteValue(HKCU, InstallerKey, OriginalPathAbsent);
    RaiseException('Could not add SpaceWiz to the user PATH.');
  end;
end;

procedure RemoveFromUserPath;
var
  AppDir, UserPath: String;
  EntryStart, EntryLength: Integer;
begin
  if not RegQueryStringValue(HKCU, InstallerKey, OwnedPathEntry, AppDir) then
    Exit;
  if RegQueryStringValue(HKCU, EnvironmentKey, 'Path', UserPath) then begin
    EntryStart := Pos(';' + LowerCase(AppDir) + ';', ';' + LowerCase(UserPath) + ';');
    EntryLength := Length(AppDir);
    if EntryStart > 0 then begin
      if EntryStart > 1 then
        Delete(UserPath, EntryStart - 1, EntryLength + 1)
      else
        Delete(UserPath, EntryStart, EntryLength + 1);
      if (UserPath = '') and RegValueExists(HKCU, InstallerKey, OriginalPathAbsent) then begin
        if not RegDeleteValue(HKCU, EnvironmentKey, 'Path') then
          RaiseException('Could not restore the original user environment.');
      end else if not WriteUserPath(UserPath) then
        RaiseException('Could not remove SpaceWiz from the user PATH.');
    end;
  end;
  RegDeleteValue(HKCU, InstallerKey, OwnedPathEntry);
  RegDeleteValue(HKCU, InstallerKey, OriginalPathAbsent);
  RegDeleteKeyIfEmpty(HKCU, InstallerKey);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  AppDir, ExistingPath, PreviousDir: String;
begin
  Result := '';
  AppDir := ExpandConstant('{app}');
  if Pos(';', AppDir) > 0 then
    Result := 'Install SpaceWiz in a folder whose path does not contain a semicolon.'
  else if RegQueryStringValue(HKCU, InstallerKey, OwnedPathEntry, PreviousDir) and
    (CompareText(PreviousDir, AppDir) <> 0) then
    Result := 'Uninstall the existing SpaceWiz before installing it in another folder.'
  else if RegValueExists(HKCU, EnvironmentKey, 'Path') and
    not RegQueryStringValue(HKCU, EnvironmentKey, 'Path', ExistingPath) then
    Result := 'The existing user PATH is not a readable string.';
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
    AddToUserPath;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    RemoveFromUserPath;
end;
