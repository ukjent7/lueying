//! 仓库任务:
//! - `pack`:把可执行文件与数据装进发布目录,生成清单、版本号与 Inno 安装包。
//! - `update-manifest`:生成签名更新清单 `lueying-manifest.json`(安装包
//!   大小、SHA-256 与多镜像)。
//! - `sign-manifest`:用 Ed25519 种子给清单签名,输出 `.sig`(客户端内置
//!   公钥验签)。
//! - `upgrade-base`:挑覆盖升级测试用的上一个已发布版本(起跑线之上)。
//! - `verify-assets`:校验包内 V1 发布代的清单、词典和语言模型。
//!
//! pack 和 verify-assets 默认要求 --v1-public-key 或 LUEYING_V1_PUBLIC_KEY。
//! 仅无公钥测试时设置 LUEYING_V1_ALLOW_CANDIDATE=1，接受无签名实验代。
//! 用法:`cargo run -p xtask -- pack --bin target/release --data data --out dist/lueying`
//! 用法:`cargo run -p xtask -- update-manifest --version 0.2.0 --name lueying-0.2.0-setup.exe --size N --sha256 <hex> --mirror <url> --out dist`
//! 用法:`cargo run -p xtask -- sign-manifest --manifest dist/lueying-manifest.json --key <种子文件>`
//! 用法:`cargo run -p xtask -- winget --version 0.2.0 --sha256 <setup哈希> --out dist/winget`
//! 用法:`gh api --paginate --slurp repos/O/R/releases | cargo run -p xtask -- upgrade-base --min 0.3.0-beta.9 --current v0.3.0-beta.10`
//! 用法:`cargo run -p xtask -- verify-assets --dir dist/lueying`

#[path = "pack.rs"]
mod pack;

#[path = "manifest.rs"]
mod manifest;

#[path = "winget.rs"]
mod winget;

#[path = "upgrade_base.rs"]
mod upgrade_base;

enum Task {
    Pack(pack::PackArgs),
    VerifyAssets(pack::VerifyAssetsArgs),
    UpdateManifest(manifest::UpdateManifestArgs),
    SignManifest(manifest::SignArgs),
    Winget(winget::WingetArgs),
    UpgradeBase(upgrade_base::UpgradeBaseArgs),
}

fn main() {
    let mut task = None;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "pack" => task = Some(Task::Pack(pack::parse_pack(&mut it))),
            "verify-assets" => task = Some(Task::VerifyAssets(pack::parse_verify_assets(&mut it))),
            "update-manifest" => {
                task = Some(Task::UpdateManifest(manifest::parse_update_manifest(
                    &mut it,
                )))
            }
            "sign-manifest" => {
                task = Some(Task::SignManifest(manifest::parse_sign_manifest(&mut it)))
            }
            "winget" => task = Some(Task::Winget(winget::parse_winget(&mut it))),
            "upgrade-base" => {
                task = Some(Task::UpgradeBase(upgrade_base::parse_upgrade_base(&mut it)))
            }
            other => {
                eprintln!("未知子命令或参数: {other}");
                std::process::exit(2);
            }
        }
    }
    let result = match task {
        Some(Task::Pack(args)) => pack::pack(args),
        Some(Task::VerifyAssets(args)) => pack::verify_assets(args),
        Some(Task::UpdateManifest(args)) => manifest::update_manifest(args),
        Some(Task::SignManifest(args)) => manifest::sign_manifest(args),
        Some(Task::Winget(args)) => winget::winget(args),
        Some(Task::UpgradeBase(args)) => upgrade_base::upgrade_base(args),
        None => {
            eprintln!(
                "用法: xtask pack ... | xtask verify-assets ... | xtask update-manifest ... | xtask sign-manifest ... | xtask winget ... | xtask upgrade-base ..."
            );
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
