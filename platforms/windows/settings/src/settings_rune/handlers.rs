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
            if close_request(s) == rune::CloseResponse::Close
                && let Some(handle) = ui_handle()
            {
                handle.close();
            }
        }
        Action::Save => save(s),
        Action::OpenScripts => actions::open_scripts(&mut s.core.settings),
        Action::OpenTypingLog => actions::open_typing_log(&mut s.core.settings),
        Action::ClearTypingLog => actions::clear_typing_log(&mut s.core.settings),
        Action::ImportLuext => actions::import_luext(&mut s.core.settings),
        Action::ApproveExtension => {
            let ids = s.core.settings.cfg.extensions.clone();
            run_operation(s, "正在更新扩展授权", move || {
                let (notice, message) = actions::approve_extensions(&ids);
                let scripts = actions::installed_scripts();
                move |s| {
                    s.core.settings.scripts = scripts;
                    s.core.settings.say(notice, message);
                }
            });
        }
        Action::RefreshExtMetrics => actions::refresh_ext_metrics(&mut s.core.settings),
        Action::OpenExtension(id) => {
            s.core.settings.clear_notice();
            s.overlay = Overlay::Extension(id);
        }
        Action::OpenOcrModels => actions::open_ocr_models(&mut s.core.settings),
        Action::OpenApps => actions::open_apps(&mut s.core.settings),
        Action::BackupExport => {
            if let Some(path) = actions::choose_backup_file(true) {
                run_operation(s, "正在备份", move || {
                    let result = actions::backup_export(&path);
                    move |s| match result {
                        Ok((notice, message)) => s.core.settings.say(notice, message),
                        Err(error) => s.core.settings.say(Notice::Error, error),
                    }
                });
            }
        }
        Action::BackupImport => restore_backup(s),
        Action::ImportUser => {
            if let Some(path) = actions::choose_user_file(false) {
                run_operation(s, "正在导入词库", move || {
                    let result = actions::import_user(&path);
                    move |s| match result {
                        Ok((reply, notice, message)) => {
                            apply_dictionary_reply(s, reply);
                            s.core.settings.say(notice, message);
                        }
                        Err(error) => s.core.settings.say(Notice::Error, error),
                    }
                });
            }
        }
        Action::ExportUser => {
            if let Some(path) = actions::choose_user_file(true) {
                run_operation(s, "正在导出词库", move || {
                    notice_result(actions::export_user(&path))
                });
            }
        }
        Action::Diagnostics => {
            if let Some(path) = actions::choose_diag_file() {
                let settings = &s.core.settings;
                let (current, cfg, groups, groups_error) = (
                    settings.current.clone(),
                    settings.cfg.clone(),
                    settings.groups.clone(),
                    settings
                        .groups_error
                        .clone()
                        .or_else(|| settings.status_loading.then(|| "尚未加载".to_string())),
                );
                run_operation(s, "正在导出诊断", move || {
                    notice_result(actions::export_diagnostics(
                        &path,
                        &current,
                        &cfg,
                        &groups,
                        groups_error.as_deref(),
                    ))
                });
            }
        }
        Action::ChooseScript => choose_script(s),
        Action::AddApp => add_app(s),
        Action::EditSecret(ext, key, title) => open_secret(s, ext, key, title),
        Action::OpenPhrases => open_text(s, TextKind::Phrases),
        Action::OpenPunct => open_text(s, TextKind::Punct),
        Action::CheckUpdate => start_update_check(s),
        Action::InstallUpdate(version) => confirm_install(s, &version),
    }
}

pub(super) fn close_request(s: &mut State) -> rune::CloseResponse {
    if s.file_operation_pending {
        s.close_when_idle = true;
        s.core.settings.say(Notice::Info, "操作完成后关闭设置");
        rune::CloseResponse::Defer
    } else {
        rune::CloseResponse::Close
    }
}

/// 串行执行设置文件与词库操作，只把结果提交给窗口线程。
pub(super) fn run_operation<F>(
    s: &mut State,
    message: &'static str,
    work: impl FnOnce() -> F + Send + 'static,
) where
    F: FnOnce(&mut State) + Send + 'static,
{
    let Some(handle) = ui_handle() else {
        return;
    };
    if s.file_operation_pending {
        s.core.settings.say(Notice::Info, "请等待当前操作完成");
        return;
    }
    s.file_operation_pending = true;
    s.core.settings.say(Notice::Info, message);
    if let Err(error) = rune::task::spawn("settings-operation", move || {
        let apply = work();
        handle.update(move |s: &mut State, tx| {
            s.file_operation_pending = false;
            apply(s);
            if std::mem::take(&mut s.close_when_idle)
                && !matches!(s.core.settings.notice, Notice::Error)
            {
                tx.close_window();
            }
        });
    }) {
        s.file_operation_pending = false;
        s.core
            .settings
            .say(Notice::Error, format!("后台任务启动失败：{error}"));
    }
}

pub(super) fn approve_and_enable(
    s: &mut State,
    id: String,
    message: String,
    replace_selection: bool,
) {
    run_operation(s, "正在更新扩展授权", move || {
        let approval = actions::approve_package(&id);
        let reload = approval
            .as_ref()
            .ok()
            .filter(|check| check.required && !check.approved)
            .map(|_| actions::reload());
        let scripts = actions::installed_scripts();
        move |s| {
            let settings = &mut s.core.settings;
            settings.scripts = scripts;
            let index = settings
                .scripts
                .iter()
                .position(|script| script.id == id && script.consent == ConsentState::Approved);
            match approval {
                Ok(_) => {
                    if let Some(index) = index {
                        if replace_selection {
                            settings.select_script(Some(index));
                        } else {
                            settings.set_extension_enabled(&id, true);
                        }
                        let (notice, message) =
                            actions::reload_notice(message, reload.unwrap_or(Ok(())));
                        settings.say(notice, message);
                    } else {
                        let message = match reload {
                            None | Some(Ok(())) => "扩展已变更，请重新查看权限".to_string(),
                            Some(Err(error)) => {
                                format!("扩展已变更，请重新查看权限；重载配置失败：{error}")
                            }
                        };
                        settings.say(Notice::Error, message);
                    }
                }
                Err(error) => settings.say(Notice::Error, format!("同意失败：{error}")),
            }
        }
    });
}

fn notice_result(result: Result<String, String>) -> impl FnOnce(&mut State) {
    move |s| match result {
        Ok(message) => s.core.settings.say(Notice::Success, message),
        Err(error) => s.core.settings.say(Notice::Error, error),
    }
}

pub(super) fn save(s: &mut State) {
    let settings = &mut s.core.settings;
    let Some(path) = settings.path.clone() else {
        settings.say(Notice::Error, "没有可写的配置路径");
        return;
    };
    if s.file_operation_pending {
        settings.say(Notice::Info, "请等待当前操作完成");
        return;
    }
    let dropped = crate::settings::ext::normalize(&mut settings.cfg, &settings.scripts);
    let before = settings.saved.clone();
    let mut saved = settings.cfg.clone();
    run_operation(s, "正在保存", move || {
        let result = config::save(&path, &before, &saved).map(|()| actions::reload());
        saved.config_issues.clear();
        move |s| {
            let settings = &mut s.core.settings;
            match result {
                Ok(reload) => {
                    settings.cfg.config_issues.clear();
                    settings.saved = saved;
                    let message = if dropped == 0 {
                        "已保存".into()
                    } else {
                        format!("已保存，移除了 {dropped} 个清单外的扩展设置")
                    };
                    let (notice, message) = actions::reload_notice(message, reload);
                    settings.say(notice, message);
                }
                Err(error) => settings.say(Notice::Error, format!("保存失败：{error}")),
            }
        }
    });
}

fn apply_dictionary_reply(s: &mut State, reply: Option<lueying_protocol::Reply>) {
    if let Some(reply) = reply
        && !reply.groups.is_empty()
    {
        s.initial_groups_pending = false;
        s.core.settings.groups_error = None;
        s.core.settings.groups = reply.groups;
    }
}

fn restore_backup(s: &mut State) {
    let Some(path) = actions::choose_backup_file(false) else {
        return;
    };
    let draft = s.core.settings.cfg.clone();
    run_operation(s, "正在恢复备份", move || {
        let result = actions::backup_import(&path);
        move |s| match result {
            Ok(mut restored) => {
                apply_dictionary_reply(s, restored.dictionary);
                let settings = &mut s.core.settings;
                if let Some(config) = restored.config {
                    if settings.cfg == draft {
                        settings.cfg = config.clone();
                        settings.saved = config;
                    } else {
                        restored
                            .message
                            .push_str("。恢复期间的未保存编辑仍保留在界面");
                    }
                }
                settings.say(restored.notice, restored.message);
            }
            Err(error) => s.core.settings.say(Notice::Error, error),
        }
    });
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
            let Some(release) = s.core.settings.begin_install() else {
                s.core
                    .settings
                    .say(Notice::Error, "没有可安装的更新,请重新检查");
                return;
            };
            let Some(handle) = ui_handle() else {
                s.core.settings.install_failed("无法获取设置窗口句柄");
                return;
            };
            let spawned = rune::task::spawn("settings-update", move || {
                match actions::download_and_run_installer(&release) {
                    Err(error) => handle.update(move |s: &mut State, _| {
                        s.core.settings.install_failed(error);
                    }),
                    Ok(()) => handle.update(|s: &mut State, tx| {
                        if close_request(s) == rune::CloseResponse::Close {
                            tx.close_window();
                        }
                    }),
                }
            });
            if let Err(error) = spawned {
                s.core
                    .settings
                    .install_failed(format!("启动下载任务失败: {error}"));
            }
        }
        ConfirmAction::Consent { id, name } => {
            approve_and_enable(s, id, format!("已同意 {name}，保存后生效"), true);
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
                let (notice, message) =
                    actions::reload_notice(format!("已保存{}", kind.title()), actions::reload());
                s.core.settings.say(notice, message);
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
        let (notice, message) = if result.is_ok() {
            actions::reload_notice(message, actions::reload())
        } else {
            (Notice::Error, message)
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
/// 每次检查带代际号,切渠道后迟到的结果会被状态机丢弃。
pub(super) fn start_update_check(s: &mut State) {
    let channel = match s.core.settings.cfg.update_channel {
        config::Channel::Beta => update::Channel::Beta,
        config::Channel::Stable => update::Channel::Stable,
    };
    let Some(generation) = s.core.settings.begin_update_check() else {
        return;
    };
    let Some(handle) = ui_handle() else {
        s.core
            .settings
            .abort_update_check(generation, "无法获取设置窗口句柄");
        return;
    };
    let spawned = rune::task::spawn("settings-update", move || {
        let result = update::check_channel(channel);
        handle.update(move |s: &mut State, _| {
            s.core
                .settings
                .finish_update_check(generation, channel, result);
        });
    });
    if let Err(error) = spawned {
        s.core
            .settings
            .abort_update_check(generation, format!("检查更新任务启动失败: {error}"));
    }
}

pub(super) fn confirm_install(s: &mut State, version: &str) {
    let Some(release) = s.core.settings.release.clone() else {
        s.core
            .settings
            .say(Notice::Error, "安装包信息已失效,请重新检查更新");
        return;
    };
    if release.version != version {
        s.core
            .settings
            .say(Notice::Error, "更新信息已变化,请重新检查更新");
        return;
    }
    let mut message = format!(
        "安装掠影 {}？\n\n设置会验证安装包并启动更新，随后关闭此窗口。",
        release.version
    );
    if s.core.settings.cfg != s.core.settings.saved {
        message.push_str("\n\n你有未保存的设置。可以取消并保存后再更新。");
    }
    s.overlay = Overlay::Confirm {
        title: "安装更新".into(),
        message,
        action: ConfirmAction::Install,
    };
}

/// 首帧后的后台加载。工作线程读取引擎状态与扩展列表，再交给界面线程。
pub(super) fn start_startup_load(handle: AppHandle<State>) {
    let fallback = handle.clone();
    let spawned = rune::task::spawn("settings-startup", move || {
        let groups = actions::call(&Request::FuzzyStats).map(|reply| reply.groups);
        let status = actions::call(&Request::Status);
        let scripts = actions::installed_scripts();
        let ppocr_ready = actions::ppocr_ready();
        let ext_metrics = actions::read_ext_metrics();
        handle.update(move |s: &mut State, _| {
            if std::mem::take(&mut s.initial_groups_pending) {
                match groups {
                    Ok(groups) => s.core.settings.groups = groups,
                    Err(error) => s.core.settings.groups_error = Some(error.to_string()),
                }
            }
            match status {
                Ok(reply) => {
                    s.core.settings.status = reply.status;
                    s.core.settings.status_error = None;
                }
                Err(error) => s.core.settings.status_error = Some(error.to_string()),
            }
            s.core.settings.status_loading = false;
            s.core.settings.scripts = scripts;
            s.core.settings.ppocr_ready = ppocr_ready;
            s.core.settings.ext_metrics = ext_metrics;
        });
    });
    if let Err(error) = spawned {
        fallback.update(move |s: &mut State, _| {
            s.core.settings.groups_error = Some(format!("启动统计查询失败：{error}"));
            s.core.settings.status_error = Some(format!("启动引擎状态查询失败：{error}"));
            s.initial_groups_pending = false;
            s.core.settings.status_loading = false;
        });
    }
}
