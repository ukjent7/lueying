; 掠影拼音输入法安装包。
;
; 安装包负责机器级动作:复制文件、注册 x64 TSF、写卸载项。
; 当前用户状态(输入法列表、自启动)交给 lueying-user.exe:
; 安装时用 runasoriginaluser 以原用户身份运行,卸载时随卸载器提权运行。
;
; 编译参数(xtask pack 与安装 E2E 共用):
;   /DPayloadDir=<发布目录>  /DOutDir=<输出目录>
;   /DVersion=<版本>  /DVersionInfo=<x.y.z.w>

#ifndef AppName
  #define AppName "掠影"
#endif
#ifndef AppId
  #define AppId "{{5F0C8C3E-9B7A-4E2D-9A6B-2C1D8E4F7A10}"
#endif
#ifndef Version
  #define Version "0.0.0"
#endif
#ifndef VersionInfo
  #define VersionInfo "0.0.0.0"
#endif
#ifndef PayloadDir
  #define PayloadDir "."
#endif
#ifndef OutDir
  #define OutDir "Output"
#endif

[Setup]
AppId={#AppId}
AppName={#AppName}
AppVersion={#Version}
AppPublisher={#AppName}
AppPublisherURL=https://github.com/ukjent7/lueying
AppSupportURL=https://github.com/ukjent7/lueying
AppUpdatesURL=https://github.com/ukjent7/lueying/releases
DefaultDirName={autopf}\lueying
DefaultGroupName={#AppName}
UsePreviousAppDir=no
DisableProgramGroupPage=yes
OutputDir={#OutDir}
OutputBaseFilename=lueying-{#Version}-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern dynamic
PrivilegesRequired=admin
; 目标系统 Windows 11 24H2(build 26100)起;只有 x64 构建,ARM64 直接拒绝。
MinVersion=10.0.26100
ArchitecturesAllowed=x64compatible and not arm64
ArchitecturesInstallIn64BitMode=x64compatible
UninstallDisplayName={#AppName}
UninstallDisplayIcon={app}\lueying-settings.exe
VersionInfoVersion={#VersionInfo}
VersionInfoDescription={#AppName} 安装程序
VersionInfoProductName={#AppName}
SetupLogging=yes
; Never register files with Restart Manager, even with /CLOSEAPPLICATIONS.
CloseApplications=no
CloseApplicationsFilterExcludes=*
RestartApplications=no

[Languages]
Name: "chinesesimplified"; MessagesFile: "ChineseSimplified.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Messages]
chinesesimplified.WelcomeLabel2=即将在您的计算机上安装 [name/ver]。
english.WelcomeLabel2=This will install [name/ver] on your computer.

[CustomMessages]
chinesesimplified.UninstallFirst=请先在 Windows 设置中卸载掠影，再运行此安装包。
english.UninstallFirst=Uninstall Lueying in Windows Settings before running this installer again.
chinesesimplified.HelperFailed=掠影安装失败：%1
english.HelperFailed=Lueying setup failed: %1

[Files]
Source: "{#PayloadDir}\lueying-server.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PayloadDir}\lueying-ext-host.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PayloadDir}\lueying-settings.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PayloadDir}\lueying-user.exe"; DestDir: "{app}"; Flags: ignoreversion; AfterInstall: SignServer
Source: "{#PayloadDir}\lueying_tsf.dll"; DestDir: "{app}"; \
    Flags: ignoreversion regserver 64bit uninsrestartdelete
Source: "{#PayloadDir}\version.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PayloadDir}\manifest.json"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\licenses\*"; DestDir: "{app}\licenses"; \
    Flags: ignoreversion recursesubdirs createallsubdirs skipifsourcedoesntexist
; 安装冒烟只验证安装/注册/卸载;发版时 xtask 会先确认词典与搭配表齐全,
; --allow-missing-data 只用于本地调试。
Source: "{#PayloadDir}\main.pyd4"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\collocation.bin"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\rerank-unified.safetensors"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\rerank-head.safetensors"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
; 一体化零停顿重排模型(约 7.5 MB)随包离线捆绑,装完即可打字即重排。
; PP-OCR 模型体积大且很少变动,仍由设置窗按需下载到用户数据目录
; (%LOCALAPPDATA%\lueying\models)。

[Icons]
Name: "{group}\掠影设置"; Filename: "{app}\lueying-settings.exe"
Name: "{group}\卸载掠影"; Filename: "{uninstallexe}"

[UninstallRun]
Filename: "{app}\lueying-user.exe"; Parameters: "--uninstall"; \
    Flags: runhidden waituntilterminated; RunOnceId: "LueyingUserCleanup"

[Code]
var
  SetupFailure: String;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if RegKeyExists(HKLM64,
      ExpandConstant('Software\Microsoft\Windows\CurrentVersion\Uninstall\{#AppId}_is1')) or
      FileExists(ExpandConstant('{app}\lueying-server.exe')) then
    Result := CustomMessage('UninstallFirst');
end;

procedure RunHelper(const Args: String; AsOriginalUser: Boolean);
var
  Helper: String;
  ResultCode: Integer;
  Started: Boolean;
begin
  Helper := ExpandConstant('{app}\lueying-user.exe');
  if AsOriginalUser then
    Started := ExecAsOriginalUser(Helper, Args, '', SW_HIDE, ewWaitUntilTerminated, ResultCode)
  else
    Started := Exec(Helper, Args, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  if not Started then
    RaiseException(Args + ': ' + SysErrorMessage(ResultCode));
  if ResultCode <> 0 then
    RaiseException(Args + ': ' + IntToStr(ResultCode));
end;

procedure SignServer;
begin
  try
    RunHelper('--sign-server', False);
  except
    SetupFailure := FmtMessage(CustomMessage('HelperFailed'), [GetExceptionMessage]);
    Log(SetupFailure);
    SuppressibleMsgBox(SetupFailure, mbCriticalError, MB_OK, IDOK);
    Abort;
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    try
      RunHelper('--install', True);
      RunHelper('--start-server', True);
    except
      SetupFailure := FmtMessage(CustomMessage('HelperFailed'), [GetExceptionMessage]);
      Log(SetupFailure);
      SuppressibleMsgBox(SetupFailure, mbCriticalError, MB_OK, IDOK);
    end;
  end;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if (CurPageID = wpFinished) and (SetupFailure <> '') then
    WizardForm.FinishedLabel.Caption := SetupFailure;
end;

function GetCustomSetupExitCode: Integer;
begin
  Result := 0;
  if SetupFailure <> '' then
    Result := 4;
end;
