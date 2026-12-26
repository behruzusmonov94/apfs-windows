; Installs WinFsp, the programs, the service and the taskbar icon. Built with Inno Setup:
;   iscc /DVersion=0.1.0 /DPrograms=C:\folder\of\exe\files /DWinFsp=C:\...\winfsp.msi installer\apfs.iss

[Setup]
AppId={{6E5B1D0C-1C0B-4B0E-9B0F-6A7D3C4E52A1}
AppName=APFS for Windows
AppVersion={#Version}
AppPublisher=APFS for Windows contributors
AppPublisherURL=https://github.com/behruzusmonov94/apfs-windows
; The service runs with all rights and expects its files here, where only
; administrators may write. See `Settings` in auto.rs.
DefaultDirName={commonpf64}\APFS for Windows
UsePreviousAppDir=no
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableWelcomePage=no
PrivilegesRequired=admin
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
MinVersion=10.0
WizardStyle=modern
Compression=lzma2
SolidCompression=yes
; The service is stopped below, in a way that saves open files.
CloseApplications=no
ChangesEnvironment=yes
SetupIconFile=..\crates\apfs-tray\icons\read.ico
UninstallDisplayIcon={app}\apfs.ico
OutputDir=..\target
OutputBaseFilename=apfs-windows-setup

[Messages]
WelcomeLabel2=After this, APFS disks appear in Explorer when you plug them in.%n%nDisks open for reading only. Changing them is experimental and must be allowed for each disk.%n%nIf it is not there yet, this also installs WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos, https://github.com/winfsp/winfsp
FinishedLabelNoIcons=Plug in an APFS disk, and it opens by itself.%n%nThe new icon next to the clock (perhaps behind the ^ arrow) shows your disks. Click it to open a disk, to allow changes, or to eject the disk before you unplug it.%n%nIf Windows offers to format the disk, decline: that would erase it.
FinishedLabel=Plug in an APFS disk, and it opens by itself.%n%nThe new icon next to the clock (perhaps behind the ^ arrow) shows your disks. Click it to open a disk, to allow changes, or to eject the disk before you unplug it.%n%nIf Windows offers to format the disk, decline: that would erase it.

[Files]
Source: "{#Programs}\apfs.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Programs}\apfs-tray.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\crates\apfs-tray\icons\read.ico"; DestDir: "{app}"; DestName: "apfs.ico"; Flags: ignoreversion
Source: "..\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#WinFsp}"; DestName: "winfsp.msi"; Flags: dontcopy

[Icons]
Name: "{commonprograms}\APFS for Windows"; Filename: "{app}\apfs-tray.exe"; IconFilename: "{app}\apfs.ico"

[Registry]
; The icon starts with Windows.
Root: HKLM64; Subkey: "SOFTWARE\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "APFS for Windows"; ValueData: """{app}\apfs-tray.exe"""; Flags: uninsdeletevalue

[Run]
; The icon needs no rights, so it gets none.
Filename: "{app}\apfs-tray.exe"; Parameters: "--welcome"; Flags: nowait runasoriginaluser

[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM apfs-tray.exe"; Flags: runhidden; RunOnceId: "Icon"
Filename: "{app}\apfs.exe"; Parameters: "auto off"; Flags: runhidden; RunOnceId: "Service"

[UninstallDelete]
Type: files; Name: "{app}\log.txt"
Type: files; Name: "{app}\state.txt"
Type: files; Name: "{app}\state.new"
Type: files; Name: "{app}\writable.txt"
Type: files; Name: "{app}\writable.new"

[Code]
const
  Environment = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';

var
  Failed: Boolean;

function HasWinFsp: Boolean;
var
  Dir: String;
begin
  Result := RegQueryStringValue(HKLM32, 'SOFTWARE\WinFsp', 'InstallDir', Dir)
    and FileExists(AddBackslash(Dir) + 'bin\winfsp-x64.dll');
end;

{ Runs before anything is copied. A text as the result stops the installation. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Result := '';
  if not HasWinFsp then begin
    ExtractTemporaryFile('winfsp.msi');
    if not Exec(ExpandConstant('{sys}\msiexec.exe'),
      '/i "' + ExpandConstant('{tmp}\winfsp.msi') + '" /qn /norestart', '', SW_HIDE, ewWaitUntilTerminated, Code) then
      Code := -1;
    { 3010 means that it works fully only after a restart. }
    if (Code <> 0) and (Code <> 3010) then begin
      Result := 'WinFsp could not be installed (error ' + IntToStr(Code) + ').';
      exit;
    end;
  end;
  { The icon has nothing to save. }
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM apfs-tray.exe', '', SW_HIDE, ewWaitUntilTerminated, Code);
  { An earlier version may be running. This waits until its disks are saved and
    closed, and fails harmlessly if there is none. }
  Exec(ExpandConstant('{sys}\net.exe'), 'stop ApfsAuto', '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

{ RegWriteStringValue keeps the type of a value that is there already, which
  matters for a Path with parts such as %SystemRoot%. }
procedure AddToPath;
var
  Path, App: String;
begin
  App := ExpandConstant('{app}');
  if not RegQueryStringValue(HKLM, Environment, 'Path', Path) then exit;
  if Pos(';' + Uppercase(App) + ';', ';' + Uppercase(Path) + ';') > 0 then exit;
  RegWriteStringValue(HKLM, Environment, 'Path', Path + ';' + App);
end;

procedure RemoveFromPath;
var
  Path, App: String;
  I: Integer;
begin
  App := ';' + ExpandConstant('{app}');
  if not RegQueryStringValue(HKLM, Environment, 'Path', Path) then exit;
  I := Pos(Uppercase(App) + ';', Uppercase(Path) + ';');
  if I = 0 then exit;
  Delete(Path, I, Length(App));
  RegWriteStringValue(HKLM, Environment, 'Path', Path);
end;

procedure CurStepChanged(Step: TSetupStep);
var
  Code, I: Integer;
  Output: TExecOutput;
  Text: String;
begin
  if Step <> ssPostInstall then exit;
  AddToPath;
  if not ExecAndCaptureOutput(ExpandConstant('{app}\apfs.exe'), 'auto on', '', SW_HIDE, ewWaitUntilTerminated, Code, Output) then
    Code := -1;
  if Code = 0 then exit;
  Failed := True;
  for I := 0 to GetArrayLength(Output.StdErr) - 1 do
    Text := Text + #13#10 + Output.StdErr[I];
  Log('auto on failed:' + Text);
  SuppressibleMsgBox('The program was installed, but opening disks by itself could not be turned on.'
    + ' Restart the computer and run this setup again.' + #13#10 + Text, mbError, MB_OK, IDOK);
end;

function GetCustomSetupExitCode: Integer;
begin
  Result := 0;
  if Failed then Result := 100;
end;

procedure CurUninstallStepChanged(Step: TUninstallStep);
begin
  if Step = usPostUninstall then RemoveFromPath;
end;
