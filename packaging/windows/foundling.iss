; Foundling's Windows installer (Inno Setup 6.3 or later).
;
; Build (from the repository root, after `cargo build --release` of
; foundling-gui, foundling-helper and foundling-cli, and after signing the
; programs; packaging/windows/build.ps1 does all of it):
;
;   iscc /DAppVersion=0.2.0 /DArch=x64 /DBinDir=..\..\target\release packaging\windows\foundling.iss
;
; Output: target\installer\Foundling-<version>-windows-<arch>-setup.exe
;
; Why a per-machine install into Program Files: the helper is started with
; administrator rights (UAC). Only administrators can change files in
; Program Files, so nobody else can swap the helper for something of theirs.
; That is also why there is no per-user ("install just for me") option.
;
; One name, two programs (the trick devenv.com uses). cargo builds the app as
; foundling-gui.exe and the command line as foundling.exe; they are installed
; under other names:
;
;   foundling.exe   the app (foundling-gui.exe, a GUI program: no console)
;   foundling.com   the command line (foundling.exe from cargo, a console program)
;
; Typing `foundling` in Command Prompt or PowerShell runs foundling.com,
; because PATHEXT lists .COM before .EXE; double-clicking foundling.exe, the
; Start menu and the desktop icon open the window with no console flashing
; up. The .com is an ordinary PE console program with another extension:
; Windows goes by the file's header, not its name, and the Authenticode
; signature (applied before the rename, by build.ps1) stays valid.
; `foundling --gui` starts foundling.exe beside it; `foundling.exe --cli`
; starts foundling.com.

#ifndef AppVersion
  #error Pass the version: iscc /DAppVersion=0.2.0 ...
#endif
#ifndef Arch
  #define Arch "x64"
#endif
#ifndef BinDir
  #define BinDir "..\..\target\release"
#endif

#if Arch == "x64"
  #define ArchAllowed "x64compatible"
#elif Arch == "arm64"
  #define ArchAllowed "arm64"
#else
  #error Arch must be x64 or arm64
#endif

[Setup]
; Never change AppId: Windows uses it to find the installed copy for upgrades
; and uninstalling. (The doubled brace is how Inno Setup writes a literal "{".)
AppId={{B24E728D-6D33-4694-B1B8-28AABFB7D2A8}
AppName=Foundling
AppVersion={#AppVersion}
AppVerName=Foundling {#AppVersion}
AppPublisher=Amazynk
AppPublisherURL=https://amazynk.com/foundling/
AppSupportURL=https://github.com/amazynk/foundling/issues
AppUpdatesURL=https://github.com/amazynk/foundling/releases
DefaultDirName={autopf}\Foundling
DisableDirPage=auto
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed={#ArchAllowed}
ArchitecturesInstallIn64BitMode={#ArchAllowed}
MinVersion=10.0
LicenseFile=..\..\LICENSE
SetupIconFile=..\icons\foundling.ico
UninstallDisplayIcon={app}\foundling.exe
UninstallDisplayName=Foundling
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
OutputDir=..\..\target\installer
OutputBaseFilename=Foundling-{#AppVersion}-windows-{#Arch}-setup
VersionInfoVersion={#AppVersion}
VersionInfoProductName=Foundling
VersionInfoDescription=Foundling setup
; Close a running Foundling before replacing its files.
CloseApplications=yes
RestartApplications=no
; Adding the folder to PATH (the "addtopath" task): tell running programs.
ChangesEnvironment=yes
ChangesAssociations=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
; So that `foundling` works in Command Prompt and PowerShell.
Name: "addtopath"; Description: "Add the foundling command to PATH, for Command Prompt and PowerShell"; GroupDescription: "Command line:"
Name: "openwith"; Description: "Show Foundling in the Open With menu for disk images (.img, .vhd, .vhdx, .vmdk, .dmg)"; GroupDescription: "File associations:"

[InstallDelete]
; Earlier versions installed the app as foundling-gui.exe and the command
; line as foundling.exe (now the app; see the top of this file).
Type: files; Name: "{app}\foundling-gui.exe"

[Files]
; The app, renamed: see the top of this file.
Source: "{#BinDir}\foundling-gui.exe"; DestDir: "{app}"; DestName: "foundling.exe"; Flags: ignoreversion
; The command line, renamed to .com so that `foundling` in a console runs it.
Source: "{#BinDir}\foundling.exe"; DestDir: "{app}"; DestName: "foundling.com"; Flags: ignoreversion
; Found by the app next to itself (foundling_ipc::helper_path).
Source: "{#BinDir}\foundling-helper.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\icons\foundling.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "..\..\THIRD-PARTY-LICENSES.md"; DestDir: "{app}"; DestName: "THIRD-PARTY-LICENSES.md"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Foundling"; Filename: "{app}\foundling.exe"; IconFilename: "{app}\foundling.ico"; AppUserModelID: "com.amazynk.Foundling"; Comment: "Get back deleted photos and files"
Name: "{autodesktop}\Foundling"; Filename: "{app}\foundling.exe"; IconFilename: "{app}\foundling.ico"; AppUserModelID: "com.amazynk.Foundling"; Tasks: desktopicon

[Registry]
; The install folder on the system PATH (removed again by the uninstaller,
; see [Code]). Program Files, so only administrators can put programs there.
Root: HKLM; Subkey: "SYSTEM\CurrentControlSet\Control\Session Manager\Environment"; ValueType: expandsz; ValueName: "Path"; ValueData: "{olddata};{app}"; Tasks: addtopath; Check: NeedsAddPath(ExpandConstant('{app}'))
; Register Foundling in the "Open With" menu for disk images without
; changing existing double-click defaults.
Root: HKLM; Subkey: "Software\Classes\Applications\foundling.exe"; ValueType: string; ValueName: "FriendlyAppName"; ValueData: "Foundling"; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\Applications\foundling.exe\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\foundling.exe"" -- ""%1"""; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\Applications\foundling.exe\SupportedTypes"; ValueType: string; ValueName: ".img"; ValueData: ""; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\Applications\foundling.exe\SupportedTypes"; ValueType: string; ValueName: ".raw"; ValueData: ""; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\Applications\foundling.exe\SupportedTypes"; ValueType: string; ValueName: ".dd"; ValueData: ""; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\Applications\foundling.exe\SupportedTypes"; ValueType: string; ValueName: ".iso"; ValueData: ""; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\Applications\foundling.exe\SupportedTypes"; ValueType: string; ValueName: ".dmg"; ValueData: ""; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\Applications\foundling.exe\SupportedTypes"; ValueType: string; ValueName: ".vhd"; ValueData: ""; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\Applications\foundling.exe\SupportedTypes"; ValueType: string; ValueName: ".vhdx"; ValueData: ""; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\Applications\foundling.exe\SupportedTypes"; ValueType: string; ValueName: ".vmdk"; ValueData: ""; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\Applications\foundling.exe\SupportedTypes"; ValueType: string; ValueName: ".qcow2"; ValueData: ""; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\Applications\foundling.exe\SupportedTypes"; ValueType: string; ValueName: ".vdi"; ValueData: ""; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\Applications\foundling.exe\SupportedTypes"; ValueType: string; ValueName: ".e01"; ValueData: ""; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\Applications\foundling.exe\SupportedTypes"; ValueType: string; ValueName: ".ex01"; ValueData: ""; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\SystemFileAssociations\.img\OpenWithList\foundling.exe"; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\SystemFileAssociations\.raw\OpenWithList\foundling.exe"; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\SystemFileAssociations\.dd\OpenWithList\foundling.exe"; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\SystemFileAssociations\.iso\OpenWithList\foundling.exe"; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\SystemFileAssociations\.dmg\OpenWithList\foundling.exe"; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\SystemFileAssociations\.vhd\OpenWithList\foundling.exe"; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\SystemFileAssociations\.vhdx\OpenWithList\foundling.exe"; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\SystemFileAssociations\.vmdk\OpenWithList\foundling.exe"; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\SystemFileAssociations\.qcow2\OpenWithList\foundling.exe"; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\SystemFileAssociations\.vdi\OpenWithList\foundling.exe"; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\SystemFileAssociations\.e01\OpenWithList\foundling.exe"; Tasks: openwith; Flags: uninsdeletekey
Root: HKLM; Subkey: "Software\Classes\SystemFileAssociations\.ex01\OpenWithList\foundling.exe"; Tasks: openwith; Flags: uninsdeletekey

[Run]
; As the person who started setup, not as administrator: the app itself
; runs unprivileged and asks for permission only when it needs it.
Filename: "{app}\foundling.exe"; Description: "{cm:LaunchProgram,Foundling}"; Flags: nowait postinstall skipifsilent runasoriginaluser

; %ProgramData%\Foundling (records for undoing drive protection after a
; crash) is deliberately left on uninstall: deleting it could leave a drive
; offline or read-only with no way for a reinstalled Foundling to undo it.

[Code]
const
  EnvKey = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';

// Whether Dir is missing from the system PATH (compared without case).
function NeedsAddPath(Dir: string): Boolean;
var
  Path: string;
begin
  if not RegQueryStringValue(HKLM, EnvKey, 'Path', Path) then
    Result := True
  else
    Result := Pos(';' + Uppercase(Dir) + ';', ';' + Uppercase(Path) + ';') = 0;
end;

// Take Dir out of the system PATH again, if it is there.
procedure RemovePath(Dir: string);
var
  Path: string;
  P: Integer;
begin
  if not RegQueryStringValue(HKLM, EnvKey, 'Path', Path) then
    exit;
  // P is where Dir starts in Path (the ';' added in front shifts by one).
  P := Pos(';' + Uppercase(Dir) + ';', ';' + Uppercase(Path) + ';');
  if P = 0 then
    exit;
  if P > 1 then
    Delete(Path, P - 1, Length(Dir) + 1)  // the ';' before it, and Dir
  else
    Delete(Path, 1, Length(Dir) + 1);     // Dir, and the ';' after it
  RegWriteExpandStringValue(HKLM, EnvKey, 'Path', Path);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    RemovePath(ExpandConstant('{app}'));
end;
