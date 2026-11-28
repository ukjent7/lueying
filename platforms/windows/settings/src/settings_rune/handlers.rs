//! 设置页动作:控件回调、选择器、确认、弹层读写与更新检查。

use super::*;

/// 一次激活:先让模型改配置,再执行它要求的平台动作。
pub(super) fn activate(s: &mut State, base: String, index: usize) {
    let id = model::Id::new(base.clone(), index);
    let switched = PageId::from_nav(&base).is_some();
    let action = s.core.settings.activate(&id);
    if switched {
        s.core.settings.clear_notice();
    }
    if let Some(action) = action {
        dispatch(s, action);
    }
}

pub(super) fn dispatch(s: &mut State, action: Action) {
    match action {
        Action::Close => {
            if let Some(handle) = ui_handle() {
                handle.close();
            }
        }
        Action::Save => actions::save(&mut s.core.settings),
        Action::OpenScripts => actions::open_scripts(&mut s.core.settings),
        Action::OpenTypingLog => actions::open_typing_log(&mut s.core.settings),
        Action::ClearTypingLog => actions::clear_typing_log(&mut s.core.settings),
        Action::ImportLuext => actions::import_luext(&mut s.core.settings),
        Action::ApproveExtension => actions::approve_extension(&mut s.core.settings),
        Action::RefreshExtMetrics => actions::refresh_ext_metrics(&mut s.core.settings),
        Action::OpenExtension(id) => {
            s.core.settings.clear_notice();
            s.overlay = Overlay::Extension(id);
        }
        Action::OpenOcrModels => actions::open_ocr_models(&mut s.core.settings),
        Action::OpenApps => actions::open_apps(&mut s.core.settings),
        Action::BackupExport => actions::backup_export(&mut s.core.settings),
        Action::BackupImport => actions::backup_import(&mut s.core.settings),
        Action::ImportUser => {
            if actions::import_user(&mut s.core.settings) {
                s.initial_groups_pending = false;
            }
        }
        Action::ExportUser => actions::export_user(&mut s.core.settings),
        Action::Diagnostics => actions::export_diagnostics(&mut s.core.settings),
        Action::ChooseScript => choose_script(s),
        Action::AddApp => add_app(s),
        Action::EditSecret(ext, key, title) => open_secret(s, ext, key, title),
        Action::OpenPhrases => open_text(s, TextKind::Phrases),
        Action::OpenPunct => open_text(s, TextKind::Punct),
        Action::CheckUpdate => start_update_check(s),
        Action::InstallUpdate(_) => confirm_install(s),
    }
}

/// 选运行期扩展:关闭、直接选中,或先弹同意确认。
pub(super) fn choose_script(s: &mut State) {
    s.core.settings.scripts = actions::installed_scripts();
    if s.core.settings.scripts.is_empty() {
        s.core
            .settings
            .say(Notice::Info, "没有已安装的扩展;点「目录」放入扩展包");
        return;
    }
    let mut items = vec!["关闭运行期扩展".to_string()];
    items.extend(
        s.core
            .settings
            .scripts
            .iter()
            .map(|script| format!("{}  {}", script.name, script.id)),
    );
    s.overlay = Overlay::Picker {
        title: "选择运行期扩展".into(),
        items,
        action: PickerAction::Script,
    };
}

pub(super) fn add_app(s: &mut State) {
    let apps = actions::running_apps(&s.core.settings.cfg.apps);
    if apps.is_empty() {
        s.core.settings.say(
            Notice::Info,
            "没有可添加的运行中程序;可打开「配置文件」手动添加",
        );
        return;
    }
    s.overlay = Overlay::Picker {
        title: "添加应用".into(),
        items: apps
            .iter()
            .map(|(exe, title)| format!("{title}  {exe}"))
            .collect(),
        action: PickerAction::AddApp,
    };
}

pub(super) fn pick(s: &mut State, action: PickerAction, index: usize) {
    s.overlay = Overlay::None;
    match action {
        PickerAction::AddApp => {
            let apps = actions::running_apps(&s.core.settings.cfg.apps);
            let Some((exe, title)) = apps.get(index) else {
                return;
            };
            s.core
                .settings
                .cfg
                .apps
                .insert(exe.clone(), lueying_server::config::AppOverride::default());
            s.core
                .settings
                .say(Notice::Info, format!("已添加 {title} ({exe});保存后生效"));
        }
        PickerAction::Script => {
            if index == 0 {
                s.core.settings.select_script(None);
                s.core
                    .settings
                    .say(Notice::Info, "已关闭运行期扩展,保存后生效");
                return;
            }
            let Some(script) = s.core.settings.scripts.get(index - 1).cloned() else {
                return;
            };
            let name = script.name.clone();
            if script.consent != ConsentState::Approved {
                s.overlay = Overlay::Confirm {
                    title: "扩展授权".into(),
                    message: crate::settings::consent::prompt(&script),
                    action: ConfirmAction::Consent {
                        id: script.id,
                        name,
                        index: index - 1,
                    },
                };
                return;
            }
            s.core.settings.select_script(Some(index - 1));
            s.core
                .settings
                .say(Notice::Info, format!("已选择 {name},保存后生效"));
        }
    }
}

pub(super) fn confirm(s: &mut State, action: ConfirmAction) {
    s.overlay = Overlay::None;
    match action {
        ConfirmAction::Install => {
            let Some(release) = s.core.release.clone() else {
                return;
            };
            s.core
                .settings
                .say(Notice::Info, "正在下载安装包;界面可以继续使用");
            if let Some(handle) = ui_handle() {
                let spawned = rune::task::spawn("settings-update", move || {
                    let result = actions::download_and_run_installer(&release);
                    handle.update(move |s: &mut State, _| match result {
                        Ok(()) => s
                            .core
                            .settings
                            .say(Notice::Success, "安装程序已启动;按提示完成更新"),
                        Err(error) => s
                            .core
                            .settings
                            .say(Notice::Error, format!("更新失败: {error}")),
                    });
                });
                if let Err(error) = spawned {
                    s.core
                        .settings
                        .say(Notice::Error, format!("启动下载任务失败: {error}"));
                }
            }
        }
        ConfirmAction::Consent { id, name, index } => {
            if let Err(error) = actions::approve_package(&id) {
                s.core
                    .settings
                    .say(Notice::Error, format!("同意失败: {error}"));
                return;
            }
            s.core.settings.scripts = actions::installed_scripts();
            s.core.settings.select_script(Some(index));
            s.core
                .settings
                .say(Notice::Info, format!("已同意 {name},保存后生效"));
        }
    }
}

pub(super) fn open_secret(s: &mut State, ext: String, key: String, title: String) {
    s.secret = TextEdit::new(ext_secret::get(&ext, &key).unwrap_or_default());
    s.overlay = Overlay::Secret { title, ext, key };
}

pub(super) fn save_secret(s: &mut State, ext: String, key: String) {
    let value = s.secret.text.clone();
    s.overlay = Overlay::None;
    let Some(handle) = ui_handle() else {
        match ext_secret::set(&ext, &key, &value) {
            Ok(()) => s.core.settings.say(Notice::Success, "已保存扩展密钥"),
            Err(error) => s
                .core
                .settings
                .say(Notice::Error, format!("保存失败: {error}")),
        }
        return;
    };
    let spawned = rune::task::spawn("settings-secret", move || {
        let result = ext_secret::set(&ext, &key, &value);
        handle.update(move |s: &mut State, _| match result {
            Ok(()) => s.core.settings.say(Notice::Success, "已保存扩展密钥"),
            Err(error) => s
                .core
                .settings
                .say(Notice::Error, format!("保存失败: {error}")),
        });
    });
    if let Err(error) = spawned {
        s.core
            .settings
            .say(Notice::Error, format!("保存任务启动失败: {error}"));
    }
}

pub(super) fn open_text(s: &mut State, kind: TextKind) {
    let Some(path) = kind.path() else {
        s.core.settings.say(Notice::Error, "没有可写的文本文件路径");
        return;
    };
    // 短语文件可以上百 KB,建目录、写模板与读盘都放后台;结果回 UI 线程
    // 再开编辑层。
    let Some(handle) = ui_handle() else {
        return;
    };
    let spawned = rune::task::spawn("settings-text", move || {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if !path.exists()
            && let Err(error) = std::fs::write(&path, kind.template())
        {
            handle.update(move |s: &mut State, _| {
                s.core
                    .settings
                    .say(Notice::Error, format!("写模板失败: {error}"));
            });
            return;
        }
        let body = std::fs::read_to_string(&path);
        handle.update(move |s: &mut State, _| match body {
            Ok(body) => {
                s.text = TextEdit::new(body);
                s.overlay = Overlay::Text {
                    title: kind.title().into(),
                    path,
                    kind,
                };
            }
            Err(error) => s
                .core
                .settings
                .say(Notice::Error, format!("读文件失败: {error}")),
        });
    });
    if let Err(error) = spawned {
        s.core
            .settings
            .say(Notice::Error, format!("读文件任务启动失败: {error}"));
    }
}

pub(super) fn save_text(s: &mut State, path: std::path::PathBuf, kind: TextKind) {
    let body = s.text.text.clone();
    s.overlay = Overlay::None;
    let Some(handle) = ui_handle() else {
        match write_text(&path, &body) {
            Ok(()) => {
                actions::reload();
                s.core
                    .settings
                    .say(Notice::Success, format!("已保存{}", kind.title()));
            }
            Err(error) => s.core.settings.say(
                Notice::Error,
                format!("写入 {} 失败: {error}", path.display()),
            ),
        }
        return;
    };
    let spawned = rune::task::spawn("settings-save-text", move || {
        let result = write_text(&path, &body);
        let message = match &result {
            Ok(()) => format!("已保存{}", kind.title()),
            Err(error) => format!("写入 {} 失败: {error}", path.display()),
        };
        if result.is_ok() {
            actions::reload();
        }
        let notice = if result.is_ok() {
            Notice::Success
        } else {
            Notice::Error
        };
        handle.update(move |s: &mut State, _| s.core.settings.say(notice, message));
    });
    if let Err(error) = spawned {
        s.core
            .settings
            .say(Notice::Error, format!("保存任务启动失败: {error}"));
    }
}

/// 临时文件 + fsync + 原子改名:断电不会留下半截文件。
pub(super) fn write_text(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    let tmp = path.with_extension("txt.tmp");
    let mut file =
        std::fs::File::create(&tmp).map_err(|e| format!("创建 {}: {e}", tmp.display()))?;
    file.write_all(text.as_bytes())
        .map_err(|e| format!("写 {}: {e}", tmp.display()))?;
    file.sync_all()
        .map_err(|e| format!("同步 {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("改名 {}: {e}", path.display()))
}

/// 后台查更新:网络慢不能卡住窗口;结果回 UI 线程再改状态。
pub(super) fn start_update_check(s: &mut State) {
    if matches!(s.core.settings.updates, UpdateState::Checking) {
        return;
    }
    let channel = match s.core.settings.cfg.update_channel {
        config::Channel::Beta => update::Channel::Beta,
        config::Channel::Stable => update::Channel::Stable,
    };
    s.core.settings.updates = UpdateState::Checking;
    let Some(handle) = ui_handle() else {
        return;
    };
    let spawned = rune::task::spawn("settings-update", move || {
        let result = update::check_channel(channel);
        handle.update(move |s: &mut State, _| {
            s.core.settings.updates = match result {
                Ok(Check::Latest) => UpdateState::Latest,
                Ok(Check::Available(release)) => {
                    let version = release.version.clone();
                    s.core.release = Some(release);
                    UpdateState::Available(version)
                }
                Ok(Check::NoRelease) => UpdateState::NoRelease,
                Err(error) => UpdateState::Failed(error),
            };
        });
    });
    if let Err(error) = spawned {
        s.core
            .settings
            .say(Notice::Error, format!("检查更新的任务启动失败: {error}"));
    }
}

pub(super) fn confirm_install(s: &mut State) {
    let Some(release) = s.core.release.clone() else {
        return;
    };
    s.overlay = Overlay::Confirm {
        title: "检查更新".into(),
        message: format!(
            "安装掠影 {}？\n\n安装包会下载到临时目录,校验后直接运行安装程序。",
            release.version
        ),
        action: ConfirmAction::Install,
    };
}

/// 首帧后的后台加载:先读引擎状态与模糊组,再补齐重排模型,最后再读
/// 一次状态。管道请求全在工作线程完成,两个 update 只搬数据,保持
/// 初始/刷新顺序,不覆盖用户已改的配置、页面或搜索。
pub(super) fn start_startup_load(handle: AppHandle<State>) {
    let fallback = handle.clone();
    let spawned = rune::task::spawn("settings-startup", move || {
        let groups = actions::call(&Request::FuzzyStats)
            .map(|reply| reply.groups)
            .unwrap_or_default();
        let status = actions::call(&Request::Status).and_then(|reply| reply.status);
        let scripts = actions::installed_scripts();
        let ppocr_ready = actions::ppocr_ready();
        let ext_metrics = actions::read_ext_metrics();
        handle.update(move |s: &mut State, _| {
            if std::mem::take(&mut s.initial_groups_pending) {
                s.core.settings.groups = groups;
            }
            s.core.settings.status = status;
            s.core.settings.status_loading = false;
            s.core.settings.scripts = scripts;
            s.core.settings.ppocr_ready = ppocr_ready;
            s.core.settings.ext_metrics = ext_metrics;
        });

        let result = crate::models::ensure();
        if result.as_ref().is_ok_and(|&count| count > 0) {
            actions::restart_server();
        }
        let status = actions::call(&Request::Status).and_then(|reply| reply.status);
        handle.update(move |s: &mut State, _| {
            s.core.settings.status = status;
            match result {
                Ok(0) => {}
                Ok(count) => s.core.settings.say(
                    Notice::Success,
                    format!("重排模型已就绪(补齐 {count} 个文件)"),
                ),
                Err(error) => s
                    .core
                    .settings
                    .say(Notice::Error, format!("重排模型补齐失败: {error}")),
            }
        });
    });
    if let Err(error) = spawned {
        eprintln!("设置后台加载任务启动失败: {error}");
        fallback.update(|s: &mut State, _| {
            s.initial_groups_pending = false;
            s.core.settings.status_loading = false;
        });
    }
}
