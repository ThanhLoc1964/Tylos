; Tylos Zero-Setup Windows User Installer (Inno Setup 6)
; Installs to %LOCALAPPDATA%\Programs\Tylos with NO UAC / Administrator prompt required.
; Supports CI version override via: ISCC.exe /DMyAppVersion=0.2.0 packaging\windows\tylos.iss

#ifndef MyAppVersion
  #define MyAppVersion "0.1.0"
#endif

#define MyAppName "Tylos"
#define MyAppPublisher "Tylos Project"
#define MyAppExeName "tylos.exe"
#define MyAppDaemonName "tylosd.exe"
#define MyAppCliName "tylos-cli.exe"

[Setup]
AppId={{9A3E4C1B-5F2D-4B8A-8D11-7E4C9A10B201}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={localappdata}\Programs\{#MyAppName}
DefaultGroupName={#MyAppName}
PrivilegesRequired=lowest
DisableProgramGroupPage=yes
OutputDir=..\..\dist
OutputBaseFilename=Tylos-Setup-x64
SetupIconFile=..\..\crates\tylos-app\assets\tylos.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ChangesEnvironment=yes
ChangesAssociations=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"
Name: "addtopath"; Description: "Add 'tylos' and 'tylos-cli' to User PATH"; GroupDescription: "Integration:"
Name: "contextmenu"; Description: "Add 'Open with Tylos' to Windows Explorer (files & folders)"; GroupDescription: "Integration:"

[Files]
Source: "..\..\dist\Tylos-Portable\tylos.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\Tylos-Portable\tylosd.exe"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\dist\Tylos-Portable\tylos-cli.exe"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\crates\tylos-app\assets\tylos.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\Tylos-Portable\README.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\Tylos-Portable\runtime\*"; DestDir: "{app}\runtime"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppExeName}"; Comment: "Tylos — Native Multi-Agent IDE"; AppUserModelID: "Tylos.IDE"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppExeName}"; Comment: "Tylos — Native Multi-Agent IDE"; AppUserModelID: "Tylos.IDE"; Tasks: desktopicon

[Registry]
; Native Windows App Identity (AppUserModelID, Win+R App Paths & Open With registration)
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\Tylos.IDE"; ValueType: string; ValueName: "DisplayName"; ValueData: "{#MyAppName}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\Tylos.IDE"; ValueType: string; ValueName: "IconUri"; ValueData: "{app}\tylos.ico"
Root: HKCU; Subkey: "Software\Classes\AppUserModelId\Tylos.IDE"; ValueType: string; ValueName: "IconBackgroundColor"; ValueData: "FF0E0E10"

Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\{#MyAppExeName}"; ValueType: string; ValueData: "{app}\{#MyAppExeName}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\{#MyAppExeName}"; ValueType: string; ValueName: "Path"; ValueData: "{app}"

Root: HKCU; Subkey: "Software\Classes\Applications\{#MyAppExeName}"; ValueType: string; ValueName: "FriendlyAppName"; ValueData: "{#MyAppName}"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Applications\{#MyAppExeName}\DefaultIcon"; ValueType: string; ValueData: "{app}\{#MyAppExeName},0"
Root: HKCU; Subkey: "Software\Classes\Applications\{#MyAppExeName}\shell\open\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" ""%1"""
; Explorer context menus: folder, folder background & files (User scope HKCU — no Admin required)
Root: HKCU; Subkey: "Software\Classes\Directory\shell\Tylos"; ValueType: string; ValueData: "Open with Tylos"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\shell\Tylos"; ValueType: string; ValueName: "Icon"; ValueData: "{app}\{#MyAppExeName},0"; Tasks: contextmenu
Root: HKCU; Subkey: "Software\Classes\Directory\shell\Tylos\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" ""%V"""; Tasks: contextmenu

Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\Tylos"; ValueType: string; ValueData: "Open with Tylos"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\Tylos"; ValueType: string; ValueName: "Icon"; ValueData: "{app}\{#MyAppExeName},0"; Tasks: contextmenu
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\Tylos\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" ""%V"""; Tasks: contextmenu

Root: HKCU; Subkey: "Software\Classes\*\shell\Tylos"; ValueType: string; ValueData: "Open with Tylos"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Classes\*\shell\Tylos"; ValueType: string; ValueName: "Icon"; ValueData: "{app}\{#MyAppExeName},0"; Tasks: contextmenu
Root: HKCU; Subkey: "Software\Classes\*\shell\Tylos\command"; ValueType: string; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Tasks: contextmenu

; Optional User PATH entry
Root: HKCU; Subkey: "Environment"; ValueType: expandsz; ValueName: "Path"; ValueData: "{olddata};{app}"; Tasks: addtopath; Check: NeedsAddPath('{app}')

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[Code]
function NeedsAddPath(Param: string): boolean;
var
  OrigPath: string;
begin
  if not RegQueryStringValue(HKEY_CURRENT_USER, 'Environment', 'Path', OrigPath) then
  begin
    Result := True;
    exit;
  end;
  Result := Pos(';' + Uppercase(Param) + ';', ';' + Uppercase(OrigPath) + ';') = 0;
end;
