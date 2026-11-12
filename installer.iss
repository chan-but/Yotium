; Yotium 安装包脚本（Inno Setup 6）
; 单文件 + LZMA2 最大压缩；安装到当前用户目录，不需要管理员权限。
; 用户数据（曲库 library.db、封面缓存、设置）保存在 %APPDATA%\Yotium，卸载时保留。

#define MyAppName "Yotium"
#define MyAppVersion "0.1.0"
#define MyAppExeName "yotium.exe"

[Setup]
AppId={{3C7E2A54-9B1D-4F6A-8E2B-5D4C1A9F7E60}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher=Yotium
DefaultDirName={autopf}\Yotium
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir=dist
OutputBaseFilename=Yotium-Setup-{#MyAppVersion}
SetupIconFile=assets\tray.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0

[Languages]
Name: "cn"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"

[Tasks]
Name: "desktopicon"; Description: "创建桌面快捷方式"; GroupDescription: "附加任务："; Flags: unchecked

[Files]
Source: "target\release\yotium.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{group}\卸载 {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "启动 {#MyAppName}"; Flags: nowait postinstall skipifsilent
