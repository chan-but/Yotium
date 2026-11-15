; Yotium 安装包脚本（Inno Setup 6）
; 单文件 + LZMA2 最大压缩；安装到当前用户可写目录，不需要管理员权限。
; 默认安装到第一个可用的非系统盘（如 D:\YotiumApp），没有则回退到当前用户程序目录。
; 用户数据（曲库 library.db、封面缓存、设置）默认保存在 D:\Yotium，卸载时保留。

#define MyAppName "Yotium"
#define MyAppVersion "0.1.0"
#define MyAppExeName "yotium.exe"

[Setup]
AppId={{3C7E2A54-9B1D-4F6A-8E2B-5D4C1A9F7E60}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher=Yotium
DefaultDirName={code:GetDefaultDir}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir=dist
OutputBaseFilename=Yotium-Setup-{#MyAppVersion}
SetupIconFile=assets\tray.ico
UninstallDisplayIcon={app}\yotium.ico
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
Name: "desktopicon"; Description: "创建桌面快捷方式"; GroupDescription: "附加任务："; Flags: checkedonce

[Files]
; 只打包程序本体与图标。运行期数据（library.db、封面缓存、设置、data-dir.txt、日志）
; 一律不进安装包：它们由程序首次启动时在数据目录自行初始化。
Source: "target\release\yotium.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "assets\tray.ico"; DestDir: "{app}"; DestName: "yotium.ico"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\yotium.ico"
Name: "{group}\卸载 {#MyAppName}"; Filename: "{uninstallexe}"; IconFilename: "{app}\yotium.ico"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\yotium.ico"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "启动 {#MyAppName}"; Flags: nowait postinstall skipifsilent

[Code]
{ 默认安装目录：优先第一个可用的非系统盘（D:、E:、F:、G:），
  都不可用时回退到当前用户程序目录，避免默认落到系统盘。 }
function GetDefaultDir(Param: String): String;
var
  I: Integer;
  Root, SysDrive: String;
begin
  SysDrive := Uppercase(Copy(ExpandConstant('{sd}'), 1, 1));
  for I := 0 to 3 do
  begin
    case I of
      0: Root := 'D:\';
      1: Root := 'E:\';
      2: Root := 'F:\';
      3: Root := 'G:\';
    end;
    if (Copy(Root, 1, 1) <> SysDrive) and DirExists(Root) then
    begin
      Result := Root + '{#MyAppName}App';
      Exit;
    end;
  end;
  Result := ExpandConstant('{autopf}\{#MyAppName}');
end;
