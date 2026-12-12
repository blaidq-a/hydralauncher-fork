; Fork: per-user installer for the Hydra fork (Inno Setup 6).
; Build: ISCC.exe /DAppVersion=5.0.1 /DSourceDir=<unzipped package>\Hydra /DOutputDir=<dir> tools\release\hydra-fork.iss
; Installs into %LOCALAPPDATA%\Programs\Hydra Fork (no admin), next to the
; official "Hydra Neo" folder rather than over it. The in-app updater updates
; this folder in place from the release zip.

#ifndef AppVersion
  #error Pass /DAppVersion=x.y.z
#endif
#ifndef SourceDir
  #error Pass /DSourceDir=<unzipped package>\Hydra
#endif
#ifndef OutputDir
  #define OutputDir "."
#endif

#define AppName "Hydra Fork"
#define AppExe "Hydra Neo.exe"

[Setup]
AppId={{6F1B7C2E-4A8D-4E3B-9C61-2D7A5B0F9E14}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=blaidq-a
AppPublisherURL=https://github.com/blaidq-a/hydralauncher-fork
DefaultDirName={localappdata}\Programs\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=Hydra-Fork-{#AppVersion}-setup
SetupIconFile={#SourcePath}\..\..\crates\hydra-gpui\resources\hydra.ico
UninstallDisplayIcon={app}\{#AppExe}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "turkish"; MessagesFile: "compiler:Languages\Turkish.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[Files]
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{group}\{cm:UninstallProgram,{#AppName}}"; Filename: "{uninstallexe}"
Name: "{userdesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent
