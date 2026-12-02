; Інсталятор rbroadcast (Inno Setup 6). Збирається скриптом installer\build.ps1.
#ifndef AppVersion
  #define AppVersion "0.1.1"
#endif

[Setup]
AppId={{6F3D2A91-4C7B-4E58-9B1A-2D8E5F7C0A34}
AppName=rbroadcast
AppVersion={#AppVersion}
AppVerName=rbroadcast {#AppVersion}
AppPublisher=Jujel666
AppPublisherURL=https://github.com/Jujel666/rbroadcast
AppSupportURL=https://github.com/Jujel666/rbroadcast/issues
AppCopyright=Copyright (c) 2026 Jujel666. MIT OR Apache-2.0
LicenseFile=LICENSE-SETUP.txt
VersionInfoVersion={#AppVersion}
VersionInfoCompany=Jujel666
VersionInfoDescription=rbroadcast setup
VersionInfoCopyright=Copyright (c) 2026 Jujel666
VersionInfoProductName=rbroadcast
VersionInfoProductVersion={#AppVersion}
DefaultDirName={autopf}\rbroadcast
DisableProgramGroupPage=yes
OutputDir=..\dist
OutputBaseFilename=rbroadcast-setup-{#AppVersion}
SetupIconFile=..\assets\rbroadcast.ico
UninstallDisplayIcon={app}\rbroadcast.exe
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=admin
; Віртуальна камера потребує Windows 11 (MFCreateVirtualCamera)
MinVersion=10.0.22000
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "ukrainian"; MessagesFile: "compiler:Languages\Ukrainian.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Ярлик на робочому столі"; GroupDescription: "Додатково:"
Name: "autostart"; Description: "Запускати разом з Windows (у треї)"; GroupDescription: "Додатково:"

[Files]
Source: "stage\rbroadcast.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "stage\DirectML.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "stage\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "stage\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion
Source: "stage\THIRD-PARTY-NOTICES.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "stage\PRIVACY.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "stage\CHANGELOG.md"; DestDir: "{app}"; Flags: ignoreversion
; DLL віртуальної камери: реєструється як COM-сервер; якщо зайнята службою Frame Server — заміниться після перезавантаження
Source: "stage\rb_vcam.dll"; DestDir: "{app}"; Flags: ignoreversion regserver restartreplace uninsrestartdelete
Source: "stage\models\*"; DestDir: "{app}\models"; Flags: ignoreversion
Source: "stage\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Dirs]
Name: "{commonappdata}\rbroadcast"

[Icons]
Name: "{autoprograms}\rbroadcast"; Filename: "{app}\rbroadcast.exe"
Name: "{autodesktop}\rbroadcast"; Filename: "{app}\rbroadcast.exe"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "rbroadcast"; ValueData: """{app}\rbroadcast.exe"" --minimized"; Tasks: autostart; Flags: uninsdeletevalue
; Автозапуск, увімкнений пізніше в самій програмі, теж прибираємо при видаленні.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "rbroadcast"; Flags: uninsdeletevalue dontcreatekey

[Run]
; Служба Frame Server (LOCAL SERVICE) читає DLL і пише журнал віртуальної камери
Filename: "{sys}\icacls.exe"; Parameters: """{commonappdata}\rbroadcast"" /grant *S-1-5-19:(OI)(CI)M /T /Q"; Flags: runhidden
Filename: "{sys}\icacls.exe"; Parameters: """{app}"" /grant *S-1-5-19:(OI)(CI)RX /T /Q"; Flags: runhidden
Filename: "{app}\rbroadcast.exe"; Description: "Запустити rbroadcast"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/IM rbroadcast.exe /F"; Flags: runhidden; RunOnceId: "KillApp"

[UninstallDelete]
Type: filesandordirs; Name: "{commonappdata}\rbroadcast"

[Code]
function VBCableInstalled(): Boolean;
var
  Names: TArrayOfString;
begin
  Result := RegGetSubkeyNames(HKLM, 'SYSTEM\CurrentControlSet\Services\VBAudioVACMME', Names)
    or RegKeyExists(HKLM, 'SYSTEM\CurrentControlSet\Services\VBAudioVACMME');
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  // Звільняємо стару DLL віртуальної камери, щоб оновлення не вимагало перезавантаження.
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/IM rbroadcast.exe /F', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Exec(ExpandConstant('{sys}\net.exe'), 'stop FrameServerMonitor', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Exec(ExpandConstant('{sys}\net.exe'), 'stop FrameServer', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Result := '';
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and (not WizardSilent) and (not VBCableInstalled()) then
    MsgBox('Для віртуального мікрофона потрібен безкоштовний VB-Audio Virtual Cable:' + #13#10 +
           'https://vb-audio.com/Cable/' + #13#10#13#10 +
           'Без нього шумодав працюватиме, але Discord/OBS не побачать оброблений мікрофон.',
           mbInformation, MB_OK);
end;
