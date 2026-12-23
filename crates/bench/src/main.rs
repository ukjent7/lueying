//! 平台界面和扩展端到端检查。V1 质量评测由 core 的 clean_eval 运行。
#[macro_use]
mod harness;
#[cfg(feature = "product-e2e")]
mod consent;
#[cfg(feature = "product-e2e")]
mod extwasm;
#[cfg(feature = "product-e2e")]
mod metrics;
mod render;
mod settings;
#[cfg(feature = "product-e2e")]
use std::path::PathBuf;
fn main() {
    let args: Vec<String> = std::env::args().collect();
    // 扩展宿主进程:服务端拉起的本可执行文件副本(见 extwasm::process)。
    #[cfg(feature = "product-e2e")]
    if args.get(1).map(String::as_str) == Some("--ext-host") && args.len() == 4 {
        let paths = lueying_ext_host::Paths {
            data: PathBuf::from(&args[2]),
            local: PathBuf::from(&args[3]),
        };
        std::process::exit(lueying_ext_host::run(paths));
    }

    let output = match &args[1..] {
        [] => None,
        [flag, path] if flag == "--out" => Some(path),
        _ => {
            eprintln!("用法: lueying-bench [--out <报告路径>]");
            std::process::exit(2)
        }
    };
    let mut report = String::from("# 掠影平台端到端检查\n");
    let mut failures = 0;
    #[cfg(feature = "product-e2e")]
    {
        // 运行期 Wasm 扩展:包校验、场景协议、隐私与热重载。
        failures += extwasm::run(&mut report);

        // 扩展服务缝:needs 门控、假提供者、热键绑定表与官方扩展。
        failures += extwasm::services::run(&mut report);

        // 扩展宿主进程:服务端经行协议驱动独立进程,宿主死循环时服务端照常返回。
        failures += extwasm::process::run(&mut report);

        // 扩展授权:同意记录、升级重新同意与热重载门控。
        failures += consent::run(&mut report);

        // 运行可见性:运行指标、快照与 CLI。
        failures += metrics::run(&mut report);
    }

    // 渲染核心:面板布局数学与设置窗光栅绘制。
    failures += render::run(&mut report);

    // 设置页模型:页面结构、点击改配置、键盘改值与焦点顺序。
    failures += settings::run(&mut report);

    if let Some(path) = output {
        std::fs::write(path, report).expect("写入检查报告");
    } else {
        print!("{report}");
    }
    if failures != 0 {
        std::process::exit(1);
    }
}
