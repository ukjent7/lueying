# 掠影

掠影是基于 Windows TSF 与 Rust 构建的中文拼音输入法。

## 特性

- **解码**：全拼与主流双拼（小鹤、自然码、微软、搜狗），音节图与词图解码，支持整句输入。
- **排序**：词频、语法搭配与语言模型重排的多层排序，并随选词自学习。
- **界面**：Direct2D 无焦点候选窗，适配高对比度与「减少动态效果」。
- **扩展**：Wasm 沙箱扩展与原生扩展，权限需用户同意后生效。
- **隐私**：词典、词库与配置默认只存本机。核心输入不联网。

## 安装

- 系统要求：Windows 11 24H2（build 26100）及以上，x64。
- 从 [Releases](https://github.com/ukjent7/lueying/releases) 下载 `lueying-<版本>-setup.exe`，以管理员身份运行。
- 按 <kbd>Win</kbd> + <kbd>Space</kbd>，切换到「掠影」。

## 基本操作

空格上屏首选，数字键选字，`-` / `=` 翻页，单击 <kbd>Shift</kbd> 切换中英文。

## 配置

在开始菜单打开「掠影设置」。配置文件位于 `%APPDATA%\lueying\config.toml`。

## 平台

Windows 是主要平台。

## 开发构建

CI 固定使用 [huacnlee/cargo](https://huacnlee.github.io/cargo/zh-CN/) 的版本，编译器仍由 `rust-toolchain.toml` 选择。本地可以用同一入口运行 `python tools/cargo_fork.py check --workspace --locked`。构建命令和产物都在项目范围内，入口下载并校验固定版本。本地也可以把默认 `cargo` 直接换成同一版本（原版保留成 `cargo.rustup`，脚本加 `--uninstall` 回滚）：`curl -fsSL https://huacnlee.github.io/cargo/install.sh | sh -s -- --version 0.103.0-2 --no-guard`。

这个分支把构建缓存放到 Cargo 的共享目录，项目的最终产物仍在各自的 `target`。使用该分支时，实验成果和需要长期保留的产物应放在构建目录之外。CI 从 Cargo 的结构化构建消息取得 TSF DLL，静态 CRT 和 Inno Setup 注册步骤照常执行。

## 许可证

[GPL-3.0-or-later](LICENSE)
