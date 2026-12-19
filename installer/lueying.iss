; 掠影拼音输入法安装包。
;
; 安装包负责机器级动作:复制文件、注册 x64 TSF、写卸载项。
; 当前用户状态(输入法列表、自启动)交给 lueying-user.exe:
; 安装时用 runasoriginaluser 以原用户身份运行,卸载时随卸载器提权运行。
;
; 编译参数(xtask pack 与安装 E2E 共用):
;   /DPayloadDir=<发布目录>  /DOutDir=<输出目录>
;   /DVersion=<版本>  /DVersionInfo=<x.y.z.w>  /DServerSigned=1(发版签名)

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
; V1 发布代仅由 xtask 显式传入 /DV1Build=1 时安装。
#ifdef V1Build
  #define V1ReleaseEnabled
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
SetupIconFile=lueying.ico
VersionInfoVersion={#VersionInfo}
VersionInfoDescription={#AppName} 安装程序
VersionInfoProductName={#AppName}
SetupLogging=yes
; 让 Restart Manager 处理本程序自己的进程。TSF 由其他应用持有，
; 被占用时安排重启替换，避免要求用户关掉正在输入的应用。
CloseApplications=yes
CloseApplicationsFilter=lueying-server.exe,lueying-ext-host.exe,lueying-settings.exe
RestartApplications=no

[Languages]
Name: "chinesesimplified"; MessagesFile: "ChineseSimplified.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Messages]
chinesesimplified.WelcomeLabel2=即将在您的计算机上安装 [name/ver]。
english.WelcomeLabel2=This will install [name/ver] on your computer.

[CustomMessages]
chinesesimplified.HelperFailed=掠影安装失败：%1
english.HelperFailed=Lueying setup failed: %1

[Files]
; 契约(锁死):安装包自身的文件复制、升级与卸载只操作 {app};
; 绝不覆盖或删除 %LOCALAPPDATA%\lueying 下的 user.tsv、学习记录与长期记忆目录。
; 个人记忆格式独立于公共资产版本,换资产清单/模型不得触碰用户数据。
; 修改本节、[UninstallRun] 或 [Code] 时不要新增任何指向该目录的条目。
Source: "{#PayloadDir}\lueying-server.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PayloadDir}\lueying-ext-host.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PayloadDir}\lueying-settings.exe"; DestDir: "{app}"; Flags: ignoreversion
#ifdef ServerSigned
Source: "{#PayloadDir}\lueying-user.exe"; DestDir: "{app}"; Flags: ignoreversion
#else
Source: "{#PayloadDir}\lueying-user.exe"; DestDir: "{app}"; Flags: ignoreversion; AfterInstall: SignServer
#endif
Source: "{#PayloadDir}\lueying-user.exe"; Flags: dontcopy noencryption
Source: "{#PayloadDir}\lueying_tsf.dll"; DestDir: "{app}"; \
    Flags: ignoreversion regserver 64bit restartreplace uninsrestartdelete
Source: "{#PayloadDir}\version.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#PayloadDir}\manifest.json"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\licenses\*"; DestDir: "{app}\licenses"; \
    Flags: ignoreversion recursesubdirs createallsubdirs skipifsourcedoesntexist
; 安装冒烟只验证安装/注册/卸载;发版时 xtask 会先确认主词典存在,
; --allow-missing-data 只用于本地调试。
Source: "{#PayloadDir}\main.pyd4"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\collocation.bin"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\rerank-unified.safetensors"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\rerank-head.safetensors"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
; 正式资产清单:列出逻辑 ID、字节长度、SHA-256 与允许的降级行为。
; 旧发布包可能没有这份文件,运行时会记录 missing 并逐文件探测。
Source: "{#PayloadDir}\assets-manifest.json"; DestDir: "{app}"; \
    Flags: ignoreversion skipifsourcedoesntexist
; 可选生产资产:条件模型、加速索引与两级训练排序模型。
; 缺失时运行时按清单声明的降级行为退回标量查询或确定性融合。
Source: "{#PayloadDir}\conditional.bin"; DestDir: "{app}"; \
    Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\conditional.lyci"; DestDir: "{app}"; \
    Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\rank-fast-v1.bin"; DestDir: "{app}"; \
    Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\rank-fusion-v1.bin"; DestDir: "{app}"; \
    Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\rerank-bidirectional-v1.bin"; DestDir: "{app}"; \
    Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\rerank-bidirectional-v1.safetensors"; DestDir: "{app}"; \
    Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\rank-intent-v1.bin"; DestDir: "{app}"; \
    Flags: ignoreversion skipifsourcedoesntexist
Source: "{#PayloadDir}\rank-calibration-v1.bin"; DestDir: "{app}"; \
    Flags: ignoreversion skipifsourcedoesntexist
#ifdef V1ReleaseEnabled
Source: "{#PayloadDir}\v1\*"; DestDir: "{app}\v1"; \
    Flags: ignoreversion recursesubdirs createallsubdirs
#endif
; 一体化零停顿重排模型(约 7.5 MB)随包离线捆绑,装完即可打字即重排。
; PP-OCR 模型体积大且很少变动,仍由设置窗按需下载到用户数据目录
; (%LOCALAPPDATA%\lueying\models)。

[Icons]
Name: "{group}\掠影设置"; Filename: "{app}\lueying-settings.exe"
Name: "{group}\卸载掠影"; Filename: "{uninstallexe}"

[UninstallRun]
; EXE 与进程清理已由 CurUninstallStepChanged 里的 --quiesce-uninstall 完成;
; 这里只收回当前用户状态:输入法列表、Run 键、开发证书。
; 契约:卸载只删 {app},不删 %LOCALAPPDATA%\lueying(个人词库与长期记忆)。
; V1 回退安全: %LOCALAPPDATA%\lueying\profile-v1 及其删除水位永远由用户状态程序保留。
#ifdef ServerSigned
Filename: "{app}\lueying-user.exe"; Parameters: "--uninstall"; \
    Flags: runhidden waituntilterminated; RunOnceId: "LueyingUserCleanup"
#else
Filename: "{app}\lueying-user.exe"; Parameters: "--uninstall --dev-signing"; \
    Flags: runhidden waituntilterminated; RunOnceId: "LueyingUserCleanup"
#endif

[Code]
var
  SetupFailure: String;
  Updating: Boolean;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Target: String;
  ResultCode: Integer;
begin
  Result := '';
  Updating := RegKeyExists(HKLM64,
    ExpandConstant('Software\Microsoft\Windows\CurrentVersion\Uninstall\{#AppId}_is1'));
  Target := ExpandConstant('{app}\lueying-server.exe');
  if not FileExists(Target) then
    exit;
  ExtractTemporaryFile('lueying-user.exe');
  { 请求该安装目录的服务退出并保存学习记录。仍占用文件时交给 Restart Manager。 }
  try
    if not ExecAsOriginalUser(ExpandConstant('{tmp}\lueying-user.exe'),
        '--prepare-update ' + AddQuotes(Target), '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
      Log('Could not start the update helper: ' + SysErrorMessage(ResultCode))
    else if ResultCode <> 0 then
      Log('Update helper could not stop the service: ' + IntToStr(ResultCode));
  except
    Log(GetExceptionMessage);
  end;
end;

{ 卸载前必须同步完成:独占打开三个 EXE、等进程真正退出、提交删除。
  失败要中止卸载并保留卸载记录,不能让 Inno 继续删出一堆残留。 }
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Helper: String;
  ResultCode: Integer;
begin
  if CurUninstallStep <> usUninstall then
    exit;
  Helper := ExpandConstant('{app}\lueying-user.exe');
  if not Exec(Helper, '--quiesce-uninstall', '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
  begin
    { Exec 失败时 ResultCode 无意义,不要把「操作成功」写进错误信息。 }
    Log('Could not run uninstall quiesce helper: ' + Helper);
    RaiseException('Could not run uninstall quiesce helper: ' + Helper);
  end;
  if ResultCode <> 0 then
  begin
    Log('Uninstall quiesce helper failed with exit code ' + IntToStr(ResultCode));
    RaiseException('Uninstall quiesce helper failed with exit code ' + IntToStr(ResultCode));
  end;
  Log('Uninstall quiesce helper finished');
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

#ifndef ServerSigned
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

#endif

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    try
      if not Updating then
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
