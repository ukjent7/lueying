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
        let mut args = std::env::args_os().skip(1);
        match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
            None => {
                imp::run();
                finish(0);
            }
            Some("install") => {
                install::run(args);
                finish(0);
            }
            Some("installed-typing") => {
                if let Err(error) = imp::installed_typing() {
                    eprintln!("{error}");
                    finish(1);
                }
                finish(0);
            }
            Some(other) => {
                eprintln!("未知测试命令：{other}");
                finish(2);
            }
        }
    }
}

/// 测试进程退出时，TSF/COM 的后台线程可能与 Rust TLS 销毁竞态，导致报告已 PASS
/// 却以 0xC0000409 结束。报告落盘后直接结束进程，只用于测试 harness。
#[cfg(windows)]
fn finish(code: i32) -> ! {
    use std::io::Write as _;
    use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

    let mut stdout = std::io::stdout();
    let _ = stdout.flush();
    let mut stderr = std::io::stderr();
    let _ = stderr.flush();
    // ExitProcess 会等 DLL detach，TSF/COM 的退出钩子可能把测试进程拖住数分钟，
    // 最后再在线程析构里 panic。测试报告已经落盘，直接终止进程。
    let _ = unsafe { TerminateProcess(GetCurrentProcess(), code as u32) };
    std::process::exit(code);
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
