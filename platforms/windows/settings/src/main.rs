//! 设置窗独立进程:输入方案、候选外观、标点、词库数据、扩展商店、更新与备份。
//!
//! 窗口是 Rune(GPU 渲染,与候选窗同一框架);页面模型在
//! `lueying_settings::settings::view`,宿主接线在 `lueying_settings::settings_rune`。
//! 保存写 `config.toml`,再经命名管道让常驻 Server 立即重载。
//!
//! `--selftest <报告路径>` 跑一遍自检:模型五页铺得开、关键控件在位,
//! Windows CI 用它确认设置窗这条链路没断。
//! `--dump-config-schema` 输出设置 schema 的 JSON,供脚本与 AI agent 读取。
//! `ext install <包>` / `ext add <来源>` 在终端里装扩展,不开窗口。
//! `models fetch` 补齐重排模型(安装器装完在后台调一次),`models status` 只报就绪数。

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "ext") {
        std::process::exit(ext_command(&args[1..]));
    }
    if args.first().is_some_and(|arg| arg == "models") {
        std::process::exit(models_command(&args[1..]));
    }
    // 平台无关:脚本与 AI agent 读取设置元数据,不需要启动窗口。
    if std::env::args().nth(1).as_deref() == Some("--dump-config-schema") {
        println!(
            "{}",
            lueying_settings::settings::schema::config_schema_text()
        );
        return;
    }
    #[cfg(windows)]
    {
        use lueying_settings::settings_rune;
        // 调试快照:独立进程渲染候选外观页,不开窗口、不跑自检。
        #[cfg(debug_assertions)]
        if std::env::args().nth(1).as_deref() == Some("--visual-settings-candidate") {
            let mut args = std::env::args().skip(2);
            let scene = match args.next().as_deref() {
                Some(
                    scene @ ("default" | "stress" | "clear" | "frosted" | "ceramic" | "solid"
                    | "contrast" | "sequence"),
                ) => scene.to_string(),
                _ => std::process::exit(2),
            };
            let Some(output) = args.next() else {
                std::process::exit(2);
            };
            let result = settings_rune::snap_candidate(&scene, output);
            if let Err(error) = result {
                eprintln!("{error}");
                std::process::exit(1);
            }
            return;
        }
        // 调试快照:独立进程渲染指定设置页,不开窗口、不跑自检。
        #[cfg(debug_assertions)]
        if std::env::args().nth(1).as_deref() == Some("--visual-settings-page") {
            let mut args = std::env::args().skip(2);
            let scene = match args.next() {
                Some(scene)
                    if matches!(
                        scene.as_str(),
                        "input" | "candidate" | "extensions" | "dictionary" | "about" | "search"
                    ) =>
                {
                    scene
                }
                _ => std::process::exit(2),
            };
            let Some(output) = args.next() else {
                std::process::exit(2);
            };
            if args.next().is_some() {
                std::process::exit(2);
            }
            let result = settings_rune::snap_page(&scene, output);
            if let Err(error) = result {
                eprintln!("{error}");
                std::process::exit(1);
            }
            return;
        }
        let mut args = std::env::args().skip(1);
        if args.next().as_deref() == Some("--selftest") {
            let path = args
                .next()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| std::env::temp_dir().join("lueying-settings-selftest.txt"));
            if let Err(e) = settings_rune::selftest(&path) {
                eprintln!("设置窗自检失败: {e}");
                std::process::exit(1);
            }
            return;
        }
        settings_rune::run();
    }
    #[cfg(not(windows))]
    println!("lueying-settings 仅支持 Windows");
}

/// `ext` 子命令:输出走调用方的终端,返回进程退出码。
fn ext_command(args: &[String]) -> i32 {
    #[cfg(windows)]
    attach_parent_console();
    match lueying_settings::ext_cli::run(args) {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

/// `models` 子命令:补齐重排模型。下载完成后让常驻服务退出,TSF 下次按键
/// 会重新拉起它并装载新模型(服务端只在启动时装载模型)。
fn models_command(args: &[String]) -> i32 {
    #[cfg(windows)]
    attach_parent_console();
    if args.first().is_some_and(|arg| arg == "status") {
        let (done, total) = lueying_settings::models::ready();
        println!("重排模型 {done}/{total}");
        return 0;
    }
    match lueying_settings::models::ensure() {
        Ok(0) => {
            println!("重排模型已就绪");
            0
        }
        Ok(count) => {
            println!("重排模型已补齐 {count} 个文件");
            #[cfg(windows)]
            lueying_settings::settings::actions::restart_server();
            0
        }
        Err(error) => {
            eprintln!("重排模型补齐失败: {error}");
            1
        }
    }
}

/// 窗口子系统进程没有控制台;挂到调用它的终端,输出才看得见。双击启动没有父控制台,失败即忽略。
#[cfg(windows)]
fn attach_parent_console() {
    use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}
