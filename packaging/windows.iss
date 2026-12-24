; Inno Setup script, used by windows.sh. Installs for the current user, without administrator rights.
#define Version GetEnv("VERSION")

[Setup]
AppId=rust-video-trimmer
AppName=Rust Video Trimmer
AppVersion={#Version}
AppPublisherURL=https://github.com/zeet2020/rust-video-trimmer
LicenseFile=..\LICENSE
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DefaultDirName={autopf}\Rust Video Trimmer
DisableProgramGroupPage=yes
UninstallDisplayIcon={app}\rust-video-trimmer.exe
SolidCompression=yes
OutputDir=..\target\windows
OutputBaseFilename=Rust_Video_Trimmer-{#Version}-setup

[Files]
Source: "..\target\windows\app\*"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Rust Video Trimmer"; Filename: "{app}\rust-video-trimmer.exe"

[Run]
Filename: "{app}\rust-video-trimmer.exe"; Description: "Start Rust Video Trimmer"; Flags: nowait postinstall skipifsilent
