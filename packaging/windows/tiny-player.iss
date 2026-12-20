[Setup]
AppId=dev.tiny-player.TinyPlayer
AppName=Tiny Player
AppVersion={#AppVersion}
AppPublisher=Tiny Player
AppPublisherURL=https://github.com/Clwury/tiny-player
VersionInfoVersion={#NumericVersion}
VersionInfoTextVersion={#AppVersion}
VersionInfoProductTextVersion={#AppVersion}
SetupIconFile=app.ico
PrivilegesRequired=lowest
DefaultDirName={autopf}\Tiny Player
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19045
UninstallDisplayIcon={app}\tiny-player.exe
UninstallFilesDir={app}\uninstall
WizardStyle=modern
Compression=lzma2
SolidCompression=yes

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "zhCN"; MessagesFile: "{#ChineseMessages}"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[Files]
Source: "{#PayloadDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\Tiny Player"; Filename: "{app}\tiny-player.exe"; WorkingDir: "{app}"
Name: "{autodesktop}\Tiny Player"; Filename: "{app}\tiny-player.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\tiny-player.exe"; WorkingDir: "{app}"; Description: "{cm:LaunchProgram,Tiny Player}"; Flags: nowait postinstall skipifsilent
