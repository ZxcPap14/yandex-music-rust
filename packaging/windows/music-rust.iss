; Inno Setup script for the Windows x64 installer.
; Build through build-installer.ps1: it prepares the staging folder and sets
; MUSIC_RUST_STAGE, MUSIC_RUST_OUT, MUSIC_RUST_VERSION, MUSIC_RUST_VERSION_QUAD.

#define AppName "Яндекс Музыка Rust"
#define AppExe "music-rust.exe"
#define StageDir GetEnv("MUSIC_RUST_STAGE")
#define OutputDir GetEnv("MUSIC_RUST_OUT")
#define AppVersion GetEnv("MUSIC_RUST_VERSION")
#define AppVersionQuad GetEnv("MUSIC_RUST_VERSION_QUAD")

; The app creates Local\music_rust_single_instance (see src/sys/windows.rs).
[Setup]
AppId={{898956b9-f96f-46b7-a737-cd5b7a142cf7}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=ZxcPap14
AppPublisherURL=https://github.com/ZxcPap14/yandex-music-rust
AppSupportURL=https://github.com/ZxcPap14/yandex-music-rust/issues
DefaultDirName={autopf}\music-rust
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename=music-rust-windows-x64-setup
SetupIconFile=..\..\icons\app.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
VersionInfoVersion={#AppVersionQuad}
VersionInfoProductVersion={#AppVersionQuad}
VersionInfoProductName={#AppName}
VersionInfoDescription={#AppName} installer
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
LanguageDetectionMethod=uilanguage
AppMutex=Local\music_rust_single_instance
CloseApplications=yes
RestartApplications=no
LicenseFile=..\..\LICENSE

[Languages]
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#StageDir}\{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "{#StageDir}\NOTICE"; DestDir: "{app}"; DestName: "NOTICE.txt"; Flags: ignoreversion
Source: "{#StageDir}\TOOLS.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\*.dll"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"; IconFilename: "{app}\{#AppExe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; IconFilename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent
