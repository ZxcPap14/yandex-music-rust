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

[Types]
Name: "full"; Description: "Все сервисы (полная установка)"
Name: "custom"; Description: "Выборочная установка"; Flags: iscustom

[Components]
Name: "service_yandex"; Description: "Яндекс Музыка"; Types: full
Name: "service_soundcloud"; Description: "SoundCloud"; Types: full
Name: "service_youtube"; Description: "YouTube Music (yt-dlp + ffmpeg)"; Types: full
Name: "service_vk"; Description: "ВКонтакте"; Types: full

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#StageDir}\{#AppExe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "{#StageDir}\NOTICE"; DestDir: "{app}"; DestName: "NOTICE.txt"; Flags: ignoreversion
Source: "{#StageDir}\*.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\TOOLS.txt"; DestDir: "{app}"; Components: service_youtube; Flags: ignoreversion
Source: "{#StageDir}\tools\yt-dlp.exe"; DestDir: "{app}\tools"; Components: service_youtube; Flags: ignoreversion
Source: "{#StageDir}\tools\ffmpeg.exe"; DestDir: "{app}\tools"; Components: service_youtube; Flags: ignoreversion

[InstallDelete]
Type: filesandordirs; Name: "{app}\tools"
Type: files; Name: "{app}\TOOLS.txt"

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"; IconFilename: "{app}\{#AppExe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; IconFilename: "{app}\{#AppExe}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
Type: files; Name: "{app}\services.txt"
Type: dirifempty; Name: "{app}\tools"

[Code]
function NextButtonClick(CurPageID: Integer): Boolean;
begin
  Result := True;
  if CurPageID = wpSelectComponents then
  begin
    if (not WizardIsComponentSelected('service_yandex')) and (not WizardIsComponentSelected('service_soundcloud')) and (not WizardIsComponentSelected('service_youtube')) and (not WizardIsComponentSelected('service_vk')) then
    begin
      MsgBox('Выберите хотя бы один музыкальный сервис.', mbError, MB_OK);
      Result := False;
    end;
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Lines: TArrayOfString;
  Yandex, SoundCloud, Youtube, Vk: String;
begin
  if CurStep = ssPostInstall then
  begin
    Yandex := '0';
    SoundCloud := '0';
    Youtube := '0';
    Vk := '0';
    if WizardIsComponentSelected('service_yandex') then Yandex := '1';
    if WizardIsComponentSelected('service_soundcloud') then SoundCloud := '1';
    if WizardIsComponentSelected('service_youtube') then Youtube := '1';
    if WizardIsComponentSelected('service_vk') then Vk := '1';
    SetArrayLength(Lines, 4);
    Lines[0] := 'yandex=' + Yandex;
    Lines[1] := 'soundcloud=' + SoundCloud;
    Lines[2] := 'youtube=' + Youtube;
    Lines[3] := 'vk=' + Vk;
    SaveStringsToFile(ExpandConstant('{app}\services.txt'), Lines, False);
  end;
end;
