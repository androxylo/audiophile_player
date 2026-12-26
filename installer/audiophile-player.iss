; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 androxylo
;
; Inno Setup 6.3+ per-machine installer for Audiophile Player (Windows 10/11 x64).
; Build via CI or locally with:
;   $env:AP_VERSION   = "0.6.1"
;   $env:AP_STAGE_DIR = "C:\path\to\audiophile-player-v0.6.1-win-x64"
;   iscc /Q installer\audiophile-player.iss
;
; Security & scope invariants:
;   - Never bundles the opt-in ACX kernel driver (drivers/ap-exclusive-acx).
;   - Firewall rule allows inbound traffic strictly on Private network profiles (no Public/remote access).
;   - Per-user config and autostart are written as the original (non-elevated) user.
;   - Uninstalling preserves the user's music library and %APPDATA%\audiophile-player.
;   - Note: Over-the-shoulder (different-account) UAC elevation is not supported for per-user
;     uninstall cleanup ([UninstallRun] has no runasoriginaluser flag in Inno Setup).

#if VER < 0x06030000
  #error "Inno Setup 6.3.0 or newer is required (ExecAndCaptureOutput)."
#endif

#define AppVer GetEnv("AP_VERSION")
#define Stage  GetEnv("AP_STAGE_DIR")

#if AppVer == ""
  #error "AP_VERSION environment variable must be set (e.g. 0.6.0)"
#endif
#if Stage == ""
  #error "AP_STAGE_DIR environment variable must be set to the extracted app-only zip folder"
#endif

#define DashPos Pos("-", AppVer)
#if DashPos > 0
  #define AppVerNum Copy(AppVer, 1, DashPos - 1)
#else
  #define AppVerNum AppVer
#endif

[Setup]
AppId={{D2873042-3D63-4A0B-B004-76820367986C}
AppName=Audiophile Player
AppVersion={#AppVer}
VersionInfoVersion={#AppVerNum}
AppVerName=Audiophile Player {#AppVer}
AppPublisher=androxylo
AppPublisherURL=https://github.com/androxylo/audiophile_player
AppSupportURL=https://github.com/androxylo/audiophile_player/issues
DefaultDirName={autopf}\Audiophile Player
DefaultGroupName=Audiophile Player
PrivilegesRequired=admin
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
MinVersion=10.0.19045
ChangesEnvironment=yes
OutputDir=..\dist
OutputBaseFilename=audiophile-player-setup-v{#AppVer}-win-x64
SetupIconFile={#Stage}\assets\audiophile-player.ico
UninstallDisplayIcon={app}\audiophile-player.exe
WizardStyle=modern
CloseApplications=yes
RestartApplications=no
DisableProgramGroupPage=yes
Compression=lzma2
SolidCompression=yes
; GPL-3.0-or-later needs no click-through EULA; LICENSE is installed into {app}.

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Messages]
ConfirmUninstall=Are you sure you want to remove %1?%n%nYour music library, settings (%%APPDATA%%\audiophile-player), and logs (%%LOCALAPPDATA%%\audiophile-player) will be kept in place.

[Files]
Source: "{#Stage}\audiophile-player.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Stage}\audiophile-player.exe"; Flags: dontcopy noencryption
Source: "{#Stage}\audiophile-player.example.toml"; DestDir: "{app}"
Source: "{#Stage}\LICENSE"; DestDir: "{app}"
Source: "{#Stage}\THIRD-PARTY-LICENSES.txt"; DestDir: "{app}"
Source: "{#Stage}\assets\audiophile-player.ico"; DestDir: "{app}\assets"
Source: "{#Stage}\docs\*"; DestDir: "{app}\docs"; Flags: recursesubdirs
; scripts\*.ps1 and install-receipt.yaml are intentionally NOT installed: tray mode replaces the launcher shim.
; The opt-in ACX kernel driver is NEVER included in this installer.

[Tasks]
Name: desktopicon; Description: "Create a desktop shortcut"; Flags: unchecked
Name: autostart;   Description: "Start with Windows"; Flags: unchecked
Name: addtopath;   Description: "Add audiophile-player to system PATH (command line / headless use)"

[Registry]
Root: HKLM; Subkey: "SYSTEM\CurrentControlSet\Control\Session Manager\Environment"; ValueType: expandsz; ValueName: "Path"; ValueData: "{olddata};{app}"; Check: NeedsAddPath(ExpandConstant('{app}')); Tasks: addtopath

[Icons]
Name: "{autoprograms}\Audiophile Player"; Filename: "{app}\audiophile-player.exe"; Parameters: "--tray"
Name: "{autodesktop}\Audiophile Player";  Filename: "{app}\audiophile-player.exe"; Parameters: "--tray"; Tasks: desktopicon

[Run]
; Firewall: inbound program rule for Private networks ONLY (no Public/remote access).
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Audiophile Player"""; Flags: runhidden
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""Audiophile Player"" dir=in action=allow program=""{app}\audiophile-player.exe"" profile=private enable=yes"; Flags: runhidden
; Per-user config and autostart written strictly as the original non-elevated user.
Filename: "{app}\audiophile-player.exe"; Parameters: "config set music_dir {code:MusicDirArg}"; Flags: runasoriginaluser runhidden; Check: HasMusicDir
Filename: "{app}\audiophile-player.exe"; Parameters: "config set device {code:DeviceArg}"; Flags: runasoriginaluser runhidden; Check: HasDevice
Filename: "{app}\audiophile-player.exe"; Parameters: "config unset device"; Flags: runasoriginaluser runhidden; Check: ShouldUnsetDevice
Filename: "{app}\audiophile-player.exe"; Parameters: "--tray-autostart on"; Flags: runasoriginaluser runhidden; Check: ShouldEnableAutostart
Filename: "{app}\audiophile-player.exe"; Parameters: "--tray"; Description: "Launch Audiophile Player"; Flags: postinstall nowait skipifsilent runasoriginaluser
; B11: silent upgrades (e.g. winget or manual /VERYSILENT) relaunch the tray unless /NORELAUNCH is passed
; (the built-in update helper passes /NORELAUNCH and relaunches with --after-update & --session-handoff).
Filename: "{app}\audiophile-player.exe"; Parameters: "--tray"; Flags: nowait runasoriginaluser; Check: ShouldSilentRelaunch

[UninstallRun]
Filename: "{app}\audiophile-player.exe"; Parameters: "stop --when now"; Flags: runhidden; RunOnceId: "StopPlayer"
Filename: "{app}\audiophile-player.exe"; Parameters: "--tray-autostart off"; Flags: runhidden; RunOnceId: "RemoveAutostart"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Audiophile Player"""; Flags: runhidden; RunOnceId: "DelFw"

[Code]
var
  MusicDirPage: TInputDirWizardPage;
  DacPage: TInputOptionWizardPage;
  DacRefreshBtn: TNewButton;
  DacNames: TArrayOfString;
  TempExeExtracted: Boolean;
  TempExePath: String;
  ParamMusicDir: String;
  ParamDevice: String;
  ExistingMusicDir: String;
  ExistingDevice: String;
  ChosenMusicDir: String;
  ChosenDevice: String;
  SavedConfigIdx: Integer;
  DeviceWriteRequested: Boolean;
  DeviceUnsetRequested: Boolean;

function CmdLineParamExists(const Param: String): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
  begin
    if CompareText(ParamStr(I), Param) = 0 then
    begin
      Result := True;
      Exit;
    end;
  end;
end;

function ShouldSilentRelaunch: Boolean;
begin
  Result := WizardSilent and (not CmdLineParamExists('/NORELAUNCH'));
end;

function EnsureTempExe: Boolean;
begin
  if not TempExeExtracted then
  begin
    try
      ExtractTemporaryFile('audiophile-player.exe');
      TempExePath := ExpandConstant('{tmp}\audiophile-player.exe');
      TempExeExtracted := FileExists(TempExePath);
    except
      TempExeExtracted := False;
    end;
  end;
  Result := TempExeExtracted;
end;

function QuoteCliArg(const S: String): String;
var
  Esc: String;
begin
  Esc := S;
  if (Length(Esc) > 0) and (Esc[Length(Esc)] = '\') then
    Esc := Esc + '\';
  Result := '"' + Esc + '"';
end;

function RunTempExeCaptureWithCode(const Args: String; var Lines: TArrayOfString; var ExitCode: Integer): Boolean;
var
  OutFile: String;
  ResultCode: Integer;
  Output: TExecOutput;
begin
  Result := False;
  ExitCode := -1;
  SetArrayLength(Lines, 0);
  if not EnsureTempExe then
    Exit;

  // Prefer ExecAsOriginalUser so config/profile reads match the non-elevated user who launched
  // Setup (falling back to ExecAndCaptureOutput if the original user cannot access {tmp}).
  OutFile := ExpandConstant('{tmp}\ap-setup-probe.out');
  DeleteFile(OutFile);
  try
    if ExecAsOriginalUser(
      ExpandConstant('{cmd}'),
      '/D /C ""' + TempExePath + '" ' + Args + ' > "' + OutFile + '""',
      '',
      SW_HIDE,
      ewWaitUntilTerminated,
      ResultCode
    ) then
    begin
      ExitCode := ResultCode;
      if (ResultCode = 0) and FileExists(OutFile) and LoadStringsFromFile(OutFile, Lines) then
      begin
        DeleteFile(OutFile);
        Result := True;
        Exit;
      end;
      if ResultCode = 4 then
      begin
        DeleteFile(OutFile);
        Exit;
      end;
    end;
  except
  end;
  DeleteFile(OutFile);

  try
    if ExecAndCaptureOutput(TempExePath, Args, '', SW_HIDE, ewWaitUntilTerminated, ResultCode, Output) then
    begin
      ExitCode := ResultCode;
      if (ResultCode = 0) and (not Output.Error) then
      begin
        Lines := Output.StdOut;
        Result := True;
      end;
    end;
  except
  end;
end;

function RunTempExeCapture(const Args: String; var Lines: TArrayOfString): Boolean;
var
  ExitCode: Integer;
begin
  Result := RunTempExeCaptureWithCode(Args, Lines, ExitCode);
end;

function DetectOriginalUserProfile: String;
var
  OutFile: String;
  ResultCode: Integer;
  Lines: TArrayOfString;
begin
  Result := '';
  OutFile := ExpandConstant('{tmp}\ap-userprofile.out');
  DeleteFile(OutFile);
  try
    if ExecAsOriginalUser(
      ExpandConstant('{cmd}'),
      '/D /C echo %USERPROFILE%> "' + OutFile + '"',
      '',
      SW_HIDE,
      ewWaitUntilTerminated,
      ResultCode
    ) then
    begin
      if (ResultCode = 0) and FileExists(OutFile) and LoadStringsFromFile(OutFile, Lines) then
      begin
        if GetArrayLength(Lines) > 0 then
          Result := Trim(Lines[0]);
      end;
    end;
  except
  end;
  DeleteFile(OutFile);
  if (Result = '') or (Result = '%USERPROFILE%') then
    Result := GetEnv('USERPROFILE');
end;

function DetectOriginalUserMusicDir: String;
var
  OutFile: String;
  ResultCode: Integer;
  Lines: TArrayOfString;
begin
  Result := '';
  // Resolve Windows Known Folder FOLDERID_Music as the original non-elevated user so OneDrive
  // Known Folder Move redirects (e.g. %USERPROFILE%\OneDrive\Music) are detected accurately.
  OutFile := ExpandConstant('{tmp}\ap-musicdir.out');
  DeleteFile(OutFile);
  try
    if ExecAsOriginalUser(
      'powershell.exe',
      '-NoProfile -NonInteractive -Command "[Environment]::GetFolderPath(''MyMusic'') | Set-Content -LiteralPath ''' + OutFile + ''' -Encoding UTF8"',
      '',
      SW_HIDE,
      ewWaitUntilTerminated,
      ResultCode
    ) then
    begin
      if (ResultCode = 0) and FileExists(OutFile) and LoadStringsFromFile(OutFile, Lines) then
      begin
        if GetArrayLength(Lines) > 0 then
          Result := Trim(Lines[0]);
      end;
    end;
  except
  end;
  DeleteFile(OutFile);
  if Result = '' then
    Result := AddBackslash(DetectOriginalUserProfile) + 'Music';
end;

function DirExistsAsOriginalUser(const Dir: String): Boolean;
var
  ResultCode: Integer;
begin
  // Elevated Setup cannot see mapped network drives (e.g. Z:\Music); probe as original user first.
  try
    if ExecAsOriginalUser(
      ExpandConstant('{cmd}'),
      '/D /C if exist "' + Dir + '\NUL" (exit 0) else (exit 1)',
      '',
      SW_HIDE,
      ewWaitUntilTerminated,
      ResultCode
    ) then
    begin
      Result := (ResultCode = 0);
      Exit;
    end;
  except
  end;
  Result := DirExists(Dir);
end;

function DirHasAnyFlacBounded(const Dir: String): Boolean;
var
  ResultCode: Integer;
  EscDir: String;
begin
  // Quick bounded check (depth <= 2, max 40 subdirs) as the original user so non-FLAC folders
  // get a helpful warning without stalling on huge libraries or slow NAS shares.
  Result := True;
  EscDir := Dir;
  StringChangeEx(EscDir, '''', '''''', True);
  try
    if ExecAsOriginalUser(
      'powershell.exe',
      '-NoProfile -NonInteractive -Command "$p=''' + EscDir + '''; $hit = Get-ChildItem -LiteralPath $p -File -Filter *.flac -ErrorAction SilentlyContinue | Select-Object -First 1; if (-not $hit) { $hit = Get-ChildItem -LiteralPath $p -Directory -ErrorAction SilentlyContinue | Select-Object -First 40 | ForEach-Object { Get-ChildItem -LiteralPath $_.FullName -File -Filter *.flac -ErrorAction SilentlyContinue | Select-Object -First 1 } | Select-Object -First 1 }; if ($hit) { exit 0 } else { exit 1 }"',
      '',
      SW_HIDE,
      ewWaitUntilTerminated,
      ResultCode
    ) then
    begin
      Result := (ResultCode = 0);
    end;
  except
  end;
end;

function JsonConfigEntryValue(const Lines: TArrayOfString; const EntryKey: String): String;
var
  I, P, StartPos: Integer;
  KeyNeedle, Line, OutStr: String;
  FoundKey: Boolean;
  Ch: Char;
  Esc: Boolean;
begin
  Result := '';
  FoundKey := False;
  KeyNeedle := '"key"';
  for I := 0 to GetArrayLength(Lines) - 1 do
  begin
    Line := Lines[I];
    if not FoundKey then
    begin
      if (Pos(KeyNeedle, Line) > 0) and (Pos('"' + EntryKey + '"', Line) > 0) then
        FoundKey := True;
      Continue;
    end;
    if Pos('}', Line) > 0 then
      FoundKey := False;
    P := Pos('"value"', Line);
    if P > 0 then
    begin
      Delete(Line, 1, P + 6);
      P := Pos(':', Line);
      if P > 0 then
      begin
        Delete(Line, 1, P);
        Line := Trim(Line);
        if (Length(Line) > 0) and (Line[1] = '"') then
        begin
          StartPos := 2;
          OutStr := '';
          Esc := False;
          for P := StartPos to Length(Line) do
          begin
            Ch := Line[P];
            if Esc then
            begin
              OutStr := OutStr + Ch;
              Esc := False;
            end
            else if Ch = '\' then
              Esc := True
            else if Ch = '"' then
              Break
            else
              OutStr := OutStr + Ch;
          end;
          Result := OutStr;
          Exit;
        end;
        Exit;
      end;
    end;
  end;
end;

procedure LoadExistingConfig;
var
  Lines: TArrayOfString;
  ExitCode: Integer;
  ResultCode: Integer;
begin
  ExistingMusicDir := '';
  ExistingDevice := '';
  if RunTempExeCaptureWithCode('config show --json', Lines, ExitCode) then
  begin
    ExistingMusicDir := Trim(JsonConfigEntryValue(Lines, 'player.music_dir'));
    ExistingDevice := Trim(JsonConfigEntryValue(Lines, 'player.device'));
  end
  else if (ExitCode = 4) and (not WizardSilent) then
  begin
    // B6: damaged config.toml — offer safe backup & reset instead of failing silently later.
    if MsgBox(
      'Your existing settings file (%APPDATA%\audiophile-player\config.toml) has a syntax error and cannot be read.' + #13#10#13#10 +
      'Back it up to config.toml.broken and start with fresh settings?',
      mbError,
      MB_YESNO or MB_DEFBUTTON1
    ) = IDYES then
    begin
      ExecAsOriginalUser(
        ExpandConstant('{cmd}'),
        '/D /C move /Y "%APPDATA%\audiophile-player\config.toml" "%APPDATA%\audiophile-player\config.toml.broken"',
        '',
        SW_HIDE,
        ewWaitUntilTerminated,
        ResultCode
      );
    end;
  end;
end;

function DetectDefaultMusicDir: String;
begin
  if ParamMusicDir <> '' then
  begin
    Result := ParamMusicDir;
    Exit;
  end;
  if ExistingMusicDir <> '' then
  begin
    Result := ExistingMusicDir;
    Exit;
  end;
  Result := DetectOriginalUserMusicDir;
end;

procedure PopulateDacPage;
var
  I, SelectedIdx, AutoIdx, ExactMatchIdx, SubstrMatchIdx: Integer;
  ExactSavedIdx, SubstrSavedIdx: Integer;
  Lines: TArrayOfString;
  RawLine, CleanName, LabelText, TargetDevice: String;
  IsAuto: Boolean;
begin
  DacPage.CheckListBox.Items.Clear;
  SetArrayLength(DacNames, 1);
  DacNames[0] := '';
  DacPage.Add('Automatic (recommended)');
  AutoIdx := 0;
  ExactMatchIdx := -1;
  SubstrMatchIdx := -1;
  ExactSavedIdx := -1;
  SubstrSavedIdx := -1;
  SavedConfigIdx := -1;

  if ChosenDevice <> '' then
    TargetDevice := ChosenDevice
  else if ParamDevice <> '' then
    TargetDevice := ParamDevice
  else
    TargetDevice := ExistingDevice;

  if RunTempExeCapture('devices --names', Lines) then
  begin
    for I := 0 to GetArrayLength(Lines) - 1 do
    begin
      RawLine := Trim(Lines[I]);
      if RawLine = '' then
        Continue;
      IsAuto := False;
      CleanName := RawLine;
      if (Length(RawLine) >= 2) and (Copy(RawLine, 1, 2) = '* ') then
      begin
        IsAuto := True;
        CleanName := Trim(Copy(RawLine, 3, Length(RawLine) - 2));
      end;
      if CleanName = '' then
        Continue;
      LabelText := CleanName;
      if IsAuto then
        LabelText := CleanName + ' (will be used automatically)';
      SetArrayLength(DacNames, GetArrayLength(DacNames) + 1);
      DacNames[GetArrayLength(DacNames) - 1] := CleanName;
      DacPage.Add(LabelText);
      if IsAuto then
        AutoIdx := GetArrayLength(DacNames) - 1;
      if TargetDevice <> '' then
      begin
        if CompareText(CleanName, TargetDevice) = 0 then
          ExactMatchIdx := GetArrayLength(DacNames) - 1
        else if (SubstrMatchIdx < 0) and (Pos(Lowercase(TargetDevice), Lowercase(CleanName)) > 0) then
          SubstrMatchIdx := GetArrayLength(DacNames) - 1;
      end;
      if ExistingDevice <> '' then
      begin
        if CompareText(CleanName, ExistingDevice) = 0 then
          ExactSavedIdx := GetArrayLength(DacNames) - 1
        else if (SubstrSavedIdx < 0) and (Pos(Lowercase(ExistingDevice), Lowercase(CleanName)) > 0) then
          SubstrSavedIdx := GetArrayLength(DacNames) - 1;
      end;
    end;
  end;

  if ExactSavedIdx >= 0 then
    SavedConfigIdx := ExactSavedIdx
  else if SubstrSavedIdx >= 0 then
    SavedConfigIdx := SubstrSavedIdx;

  // If the user already has a saved DAC in config.toml that is currently disconnected/powered off,
  // keep it selectable and preselected so upgrading with the DAC off never erases their choice.
  if (ExistingDevice <> '') and (SavedConfigIdx < 0) then
  begin
    SetArrayLength(DacNames, GetArrayLength(DacNames) + 1);
    SavedConfigIdx := GetArrayLength(DacNames) - 1;
    DacNames[SavedConfigIdx] := ExistingDevice;
    DacPage.Add(ExistingDevice + ' (currently configured, not connected)');
    if (TargetDevice <> '') and (CompareText(TargetDevice, ExistingDevice) = 0) then
      ExactMatchIdx := SavedConfigIdx;
  end;

  // B1: default to index 0 ("Automatic (recommended)") whenever there is no saved/param device
  // so pressing Next never silently pins a single device.
  if DeviceUnsetRequested then
    SelectedIdx := 0
  else if ExactMatchIdx >= 0 then
    SelectedIdx := ExactMatchIdx
  else if SubstrMatchIdx >= 0 then
    SelectedIdx := SubstrMatchIdx
  else
    SelectedIdx := 0;

  if GetArrayLength(DacNames) = 1 then
    DacPage.SubCaptionLabel.Caption :=
      'No DAC found. Plug it in and switch it on, then click Refresh list. You can also continue with Automatic.'
  else
    DacPage.SubCaptionLabel.Caption :=
      'Choose your output DAC, or leave Automatic selected:';

  DacPage.SelectedValueIndex := SelectedIdx;
  DacPage.CheckListBox.Refresh;
end;

procedure OnDacRefreshClick(Sender: TObject);
begin
  PopulateDacPage;
end;

procedure InitializeWizard;
begin
  TempExeExtracted := False;
  ParamMusicDir := Trim(ExpandConstant('{param:MUSICDIR|}'));
  ParamDevice := Trim(ExpandConstant('{param:DEVICE|}'));
  ChosenMusicDir := ParamMusicDir;
  ChosenDevice := ParamDevice;
  SavedConfigIdx := -1;
  DeviceWriteRequested := False;
  DeviceUnsetRequested := False;

  if not WizardSilent then
    LoadExistingConfig;

  MusicDirPage := CreateInputDirPage(
    wpSelectDir,
    'Music Folder',
    'Where is your FLAC music library?',
    'Select the folder containing your FLAC files (Audiophile Player only reads this folder and never modifies your music files):',
    False,
    'Music'
  );
  MusicDirPage.Add('');
  MusicDirPage.Values[0] := DetectDefaultMusicDir;

  DacPage := CreateInputOptionPage(
    MusicDirPage.ID,
    'Output DAC',
    'Which audio device should Audiophile Player use?',
    'Choose your output DAC, or leave Automatic selected:',
    True,
    False
  );
  DacPage.CheckListBox.Height := DacPage.CheckListBox.Height - ScaleY(34);
  DacRefreshBtn := TNewButton.Create(DacPage);
  DacRefreshBtn.Parent := DacPage.Surface;
  DacRefreshBtn.Caption := 'Refresh list';
  DacRefreshBtn.Left := DacPage.CheckListBox.Left;
  DacRefreshBtn.Top := DacPage.CheckListBox.Top + DacPage.CheckListBox.Height + ScaleY(8);
  DacRefreshBtn.Width := ScaleX(110);
  DacRefreshBtn.Height := ScaleY(24);
  DacRefreshBtn.OnClick := @OnDacRefreshClick;
  if not WizardSilent then
    PopulateDacPage;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if (not WizardSilent) and (DacPage <> nil) and (CurPageID = DacPage.ID) then
    PopulateDacPage;
end;

function NextButtonClick(CurPageID: Integer): Boolean;
var
  Dir: String;
  Idx: Integer;
begin
  Result := True;
  // On silent installs/upgrades, Inno simulates Next clicks; never let wizard page defaults
  // overwrite saved config values unless explicit /MUSICDIR= or /DEVICE= parameters were passed.
  if WizardSilent then
    Exit;

  if (MusicDirPage <> nil) and (CurPageID = MusicDirPage.ID) then
  begin
    Dir := Trim(MusicDirPage.Values[0]);
    if (Dir <> '') and (not DirExistsAsOriginalUser(Dir)) then
    begin
      if MsgBox(
        'The folder "' + Dir + '" does not exist yet (for network shares, \\server\share paths work most reliably).' + #13#10#13#10 + 'Use it anyway?',
        mbConfirmation,
        MB_YESNO or MB_DEFBUTTON2
      ) = IDNO then
      begin
        Result := False;
        Exit;
      end;
    end
    else if (Dir <> '') and (not DirHasAnyFlacBounded(Dir)) then
    begin
      if MsgBox(
        'No FLAC files were found in "' + Dir + '". Audiophile Player plays FLAC files only.' + #13#10#13#10 + 'Use this folder anyway?',
        mbConfirmation,
        MB_YESNO or MB_DEFBUTTON1
      ) = IDNO then
      begin
        Result := False;
        Exit;
      end;
    end;
    ChosenMusicDir := Dir;
  end
  else if (DacPage <> nil) and (CurPageID = DacPage.ID) then
  begin
    Idx := DacPage.SelectedValueIndex;
    if (ExistingDevice <> '') and (Idx = SavedConfigIdx) then
    begin
      // User kept their existing configured DAC untouched; preserve exact config value.
      ChosenDevice := '';
      DeviceWriteRequested := False;
      DeviceUnsetRequested := False;
    end
    else if (Idx > 0) and (Idx < GetArrayLength(DacNames)) then
    begin
      ChosenDevice := DacNames[Idx];
      DeviceWriteRequested := True;
      DeviceUnsetRequested := False;
    end
    else
    begin
      ChosenDevice := '';
      DeviceWriteRequested := False;
      // Only run `config unset device` if a saved device existed and the user actively switched
      // it back to Automatic.
      DeviceUnsetRequested := (ExistingDevice <> '');
    end;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ExistingExe: String;
  ResultCode: Integer;
begin
  Result := '';
  ExistingExe := ExpandConstant('{app}\audiophile-player.exe');
  if FileExists(ExistingExe) then
  begin
    ExecAsOriginalUser(ExistingExe, 'stop --when now', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  end;
end;

function HasMusicDir: Boolean;
begin
  if WizardSilent then
    Result := ParamMusicDir <> ''
  else
    Result := (Trim(ChosenMusicDir) <> '') and ((ExistingMusicDir = '') or (CompareText(Trim(ChosenMusicDir), ExistingMusicDir) <> 0));
end;

function MusicDirArg(Param: String): String;
begin
  if WizardSilent then
    Result := QuoteCliArg(ParamMusicDir)
  else
    Result := QuoteCliArg(Trim(ChosenMusicDir));
end;

function HasDevice: Boolean;
begin
  if WizardSilent then
    Result := ParamDevice <> ''
  else
    Result := DeviceWriteRequested and (Trim(ChosenDevice) <> '');
end;

function DeviceArg(Param: String): String;
begin
  if WizardSilent then
    Result := QuoteCliArg(ParamDevice)
  else
    Result := QuoteCliArg(Trim(ChosenDevice));
end;

function ShouldUnsetDevice: Boolean;
begin
  Result := (not WizardSilent) and DeviceUnsetRequested;
end;

function ShouldEnableAutostart: Boolean;
begin
  if WizardSilent then
    Result := ExpandConstant('{param:AUTOSTART|0}') = '1'
  else
    Result := WizardIsTaskSelected('autostart');
end;

function NeedsAddPath(Dir: String): Boolean;
var
  OrigPath: String;
begin
  if not RegQueryStringValue(HKEY_LOCAL_MACHINE, 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment', 'Path', OrigPath) then
  begin
    Result := True;
    Exit;
  end;
  Result := Pos(';' + Uppercase(Dir) + ';', ';' + Uppercase(OrigPath) + ';') = 0;
end;

procedure RemoveDirFromSystemPath(const Dir: String);
var
  OrigPath, Target, UpperPath, UpperTarget, NewPath: String;
  P: Integer;
begin
  if not RegQueryStringValue(HKEY_LOCAL_MACHINE, 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment', 'Path', OrigPath) then
    Exit;
  Target := RemoveBackslashUnlessRoot(Trim(Dir));
  if Target = '' then
    Exit;
  UpperPath := ';' + Uppercase(OrigPath) + ';';
  UpperTarget := ';' + Uppercase(Target) + ';';
  P := Pos(UpperTarget, UpperPath);
  if P = 0 then
    Exit;
  NewPath := Copy(OrigPath, 1, P - 1) + Copy(OrigPath, P + Length(Target) + 1, MaxInt);
  while (Length(NewPath) > 0) and (NewPath[1] = ';') do
    Delete(NewPath, 1, 1);
  while (Length(NewPath) > 0) and (NewPath[Length(NewPath)] = ';') do
    Delete(NewPath, Length(NewPath), 1);
  RegWriteExpandStringValue(HKEY_LOCAL_MACHINE, 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment', 'Path', NewPath);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
    RemoveDirFromSystemPath(ExpandConstant('{app}'));
end;
