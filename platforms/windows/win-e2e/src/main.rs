//! Windows 全链路 E2E:进程内直调 DllRegisterServer 注册 DLL → 激活本输入法 →
//! 自建 RichEdit 宿主(TSF 文本存区)→ SendInput 注入「nihao+空格」→ 读回「你好」,
//! 再切英文打 ASCII、切回中文验证全局模式。产物 target/win-e2e-report.md。

fn main() {
    #[cfg(not(windows))]
    {
        eprintln!("此 E2E 需要 Windows");
        std::process::exit(1);
    }
    #[cfg(windows)]
    {
        // `install` 子命令跑安装/卸载冒烟,无参数跑 TSF 全链路。
        if std::env::args().nth(1).as_deref() == Some("install") {
            install::run();
        } else {
            imp::run();
        }
    }
}

#[cfg(windows)]
mod imp;

/// 安装/卸载冒烟(`install` 子命令)。
#[cfg(windows)]
mod install;

/// 扩展运行指标快照:扩展宿主写入后检查 shot-ocr 的内存与派发。
#[cfg(windows)]
mod ext_metrics;

/// 扩展平台验证(任务书 V1–V8):OCR、体积、UIA 可编辑、热键,报告进 artifact。
#[cfg(windows)]
mod verify;
