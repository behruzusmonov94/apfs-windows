; Installs WinFsp, the program and its service. Built with Inno Setup:
;   iscc /DVersion=0.1.0 /DApfs=C:\...\apfs.exe /DWinFsp=C:\...\winfsp.msi installer\apfs.iss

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
UninstallDisplayIcon={app}\apfs.exe
OutputDir=..\target
OutputBaseFilename=apfs-windows-setup

[Messages]
WelcomeLabel2=After this, APFS disks appear in Explorer when you plug them in.%n%nDisks open for reading only. Changing them is experimental and must be allowed for each disk.%n%nIf it is not there yet, this also installs WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos, https://github.com/winfsp/winfsp
FinishedLabelNoIcons=Plug in an APFS disk, and it appears in Explorer within a few seconds.%n%nIf Windows offers to format the disk, decline: that would erase it.%n%nBefore unplugging, use "Safely Remove Hardware" in the taskbar.%n%nTo allow changes on a disk, open a terminal as Administrator and run:%napfs auto write NAME

[Files]
Source: "{#Apfs}"; DestDir: "{app}"; DestName: "apfs.exe"; Flags: ignoreversion
Source: "..\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#WinFsp}"; DestName: "winfsp.msi"; Flags: dontcopy

[UninstallRun]
Filename: "{app}\apfs.exe"; Parameters: "auto off"; Flags: runhidden; RunOnceId: "Service"

[UninstallDelete]
Type: files; Name: "{app}\log.txt"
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
