//! 发布打包:装配可执行文件与数据、生成清单与版本号、编 Inno 安装包。
//!
//! `main` 的 `#[path]` 子模块(src 保持扁平)。

use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) struct PackArgs {
    bin: PathBuf,
    data: PathBuf,
    out: PathBuf,
    version: String,
    /// 当前 checkout 的仓库根;缺省用编译期 CARGO_MANIFEST_DIR 的父目录。
    /// 跨 runner 执行 xtask.exe 时用 `--root .` 读取本 tag 的安装脚本与许可。
    root: Option<PathBuf>,
    allow_missing_data: bool,
    server_signed: bool,
}

pub(crate) fn parse_pack(it: &mut impl Iterator<Item = String>) -> PackArgs {
    let mut args = PackArgs {
        bin: PathBuf::from("target/release"),
        data: PathBuf::from("data"),
        out: PathBuf::from("dist/lueying"),
        version: env!("CARGO_PKG_VERSION").to_string(),
        root: None,
        allow_missing_data: false,
        server_signed: false,
    };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--bin" => args.bin = it.next().map(PathBuf::from).unwrap_or(args.bin),
            "--data" => args.data = it.next().map(PathBuf::from).unwrap_or(args.data),
            "--out" => args.out = it.next().map(PathBuf::from).unwrap_or(args.out),
            "--version" => args.version = it.next().unwrap_or(args.version),
            "--root" => args.root = it.next().map(PathBuf::from).or(args.root),
            "--allow-missing-data" => args.allow_missing_data = true,
            "--server-signed" => args.server_signed = true,
            other => {
                eprintln!("未知参数: {other}");
                std::process::exit(2);
            }
        }
    }
    args
}

/// 发布目录的必需文件。
const PACK_BINS: &[&str] = &[
    "lueying-server.exe",
    "lueying-ext-host.exe",
    "lueying-settings.exe",
    "lueying-user.exe",
];
const PACK_DLL: &str = "lueying_tsf.dll";
/// 发布包自带词典、搭配表和单阶段重排模型。
const PACK_DATA: &[&str] = &[
    "main.pyd4",
    "collocation.bin",
    "rerank-unified.safetensors",
    "rerank-head.safetensors",
];
/// 发布体积门禁:只带词典后发布目录约 80 MiB、安装包约 25 MB。
/// 产品上限是安装包 200 MB;发布目录按当前压缩比约一半折算,只防失控。
const MAX_PAYLOAD_BYTES: u64 = 400 * 1024 * 1024;
const MAX_SETUP_BYTES: u64 = 200 * 1000 * 1000;

pub(crate) fn pack(args: PackArgs) -> Result<(), String> {
    let version =
        semver::Version::parse(&args.version).map_err(|e| format!("发布版本无效: {e}"))?;
    let out = std::path::absolute(&args.out).map_err(|e| format!("解析输出目录: {e}"))?;
    let parent = out.parent().ok_or("发布目录没有父目录")?;
    let setup = parent.join(format!("lueying-{version}-setup.exe"));
    for path in [&out, &setup] {
        require_absent(path).map_err(|error| format!("检查 {}: {error}", path.display()))?;
    }

    std::fs::create_dir_all(parent).map_err(|e| format!("创建 {}: {e}", parent.display()))?;
    let staging = tempfile::tempdir_in(parent).map_err(|e| format!("创建暂存目录: {e}"))?;
    let payload = staging.path().join("payload");
    std::fs::create_dir(&payload).map_err(|e| format!("创建暂存包: {e}"))?;
    let mut files = Vec::new();
    for name in PACK_BINS.iter().copied().chain([PACK_DLL]) {
        copy_file(&args.bin.join(name), &payload, name, &mut files)?;
    }
    for &name in PACK_DATA {
        let source = [args.data.join(name), args.data.join("rerank").join(name)]
            .into_iter()
            .find(|path| path.is_file());
        match source {
            Some(source) => copy_file(&source, &payload, name, &mut files)?,
            None if args.allow_missing_data => println!("警告: 缺少数据文件 {name},跳过"),
            None => return Err(format!("缺少数据文件 {name}")),
        }
    }

    // 许可与第三方署名随二进制分发。主程序 GPL 放根目录;LM 运行时与两档
    // 重排模型是 Apache-2.0,放 licenses/,避免安装包里只有可执行文件。
    let root = repository_root(&args.root)?;
    let license = root.join("LICENSE");
    if license.exists() {
        copy_file(&license, &payload, "LICENSE", &mut files)?;
    }
    let licenses = payload.join("licenses");
    std::fs::create_dir_all(&licenses).map_err(|e| format!("创建 {}: {e}", licenses.display()))?;
    let apache_license = root.join("crates/rerank/LICENSE");
    if apache_license.exists() {
        copy_file(
            &apache_license,
            &payload,
            "licenses/Apache-2.0.txt",
            &mut files,
        )?;
    }
    let cc_license = root.join("licenses/CC-BY-4.0.txt");
    copy_file(&cc_license, &payload, "licenses/CC-BY-4.0.txt", &mut files)?;
    // 模型仓库的 NOTICE 是训练语料署名,Apache-2.0 要求随权重一起再分发。
    let model_notice = [args.data.join("rerank/NOTICE"), args.data.join("NOTICE")]
        .into_iter()
        .find(|path| path.exists());
    if let Some(path) = model_notice {
        copy_file(&path, &payload, "licenses/NOTICE", &mut files)?;
    }
    for name in [
        "Rune-MIT.txt",
        "Rune-THIRD-PARTY-NOTICES.md",
        "Rune-Inter-LICENSE.txt",
        "Rune-IBM-Plex-Mono-LICENSE.txt",
    ] {
        copy_file(
            &root.join("licenses").join(name),
            &payload,
            &format!("licenses/{name}"),
            &mut files,
        )?;
    }

    let notice = "\
# 随包第三方许可与署名

- Rune UI 框架(候选窗与设置窗界面层):MIT,https://github.com/ukjent7/rune;全文见 Rune-MIT.txt 与 Rune-THIRD-PARTY-NOTICES.md。

- 掠影词典:GPL-3.0-or-later,https://github.com/ukjent7/lueying-dict;\
词频来自 Ultra-FineWeb(Apache-2.0)、FineWeb-2(ODC-By)、LCCC(MIT)与 Common Crawl,\
读音来自 pinyin-data、phrase-pinyin-data(MIT)、CC-CEDICT(CC BY-SA 4.0)与 g2pW 模型(Apache-2.0);\
新词候选的词形来自万象词库(CC BY 4.0,作者 amzxyz,https://github.com/amzxyz/rime-wanxiang)\
与白霜词库(GPL-3.0,https://github.com/gaboolic/rime-frost),词频与读音不取自这两者。
- 掠影搭配表 (LYCL):GPL-3.0-or-later,https://github.com/ukjent7/lueying-dict;\
与词典同词表、同语料来源构建。
- chinese-ime-lm:Apache-2.0,https://github.com/metasequoiaime/chinese-ime-lm,\
commit 1c90f5ee1b76ecf18d5171ef78a4dc076a0bb0d8 (release rerank-v2);全文见 Apache-2.0.txt。
- 随包一体化零停顿重排模型(约 7.5 MB):DeepUp-9L W4E8 骨干 + SetDecisionHeadV2,Apache-2.0,\
在 chinese-ime-lm 上游权重上蒸馏微调;冻结集验收零误剪(0/757),\
与上游 8M/25M 两档同为 Apache-2.0 再分发。
- pinyin-ime-keystroke-reranker-8M:Apache-2.0,\
https://huggingface.co/msime/pinyin-ime-keystroke-reranker-8M,\
revision ea91fcbc94ab8d801faab250ee02d78ed0de5b77。
- pinyin-ime-keystroke-reranker-25M:Apache-2.0,\
https://huggingface.co/msime/pinyin-ime-keystroke-reranker-25M,\
revision 9ce963999bd40ebede9f73f7e39a200e8d50f25e。
- PP-OCRv6 small det/rec:Apache-2.0,\
https://huggingface.co/PaddlePaddle/PP-OCRv6_small_det_onnx (revision \
28fe5895c24fd108c19eb3e8479f4ab385fbfc62)、\
https://huggingface.co/PaddlePaddle/PP-OCRv6_small_rec_onnx (revision \
b8f84f0b80c529de40b4fbb3544b84fa7233a513);\
词表从 rec 仓库的 inference.yml 提取,未修改模型;全文见 Apache-2.0.txt。
";
    std::fs::write(licenses.join("README.md"), notice)
        .map_err(|e| format!("写 licenses/README.md: {e}"))?;
    files.push(("licenses/README.md".into(), notice.len() as u64));

    std::fs::write(payload.join("version.txt"), format!("{}\n", args.version))
        .map_err(|e| format!("写 version.txt: {e}"))?;
    let manifest = serde_json::json!({
        "name": "lueying",
        "version": args.version,
        "files": files.iter().map(|(name, bytes)| {
            serde_json::json!({ "path": name, "bytes": bytes })
        }).collect::<Vec<_>>(),
    });
    std::fs::write(
        payload.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).map_err(|e| format!("生成清单: {e}"))?,
    )
    .map_err(|e| format!("写 manifest.json: {e}"))?;

    let total: u64 = files.iter().map(|(_, bytes)| *bytes).sum();
    if total > MAX_PAYLOAD_BYTES {
        return Err(format!(
            "发布目录 {:.1} MiB 超过体积门禁 {:.1} MiB",
            total as f64 / (1024.0 * 1024.0),
            MAX_PAYLOAD_BYTES as f64 / (1024.0 * 1024.0)
        ));
    }
    println!(
        "发布目录 {}: {} 个文件, {:.1} MiB",
        out.display(),
        files.len() + 2,
        total as f64 / (1024.0 * 1024.0)
    );
    let compiled = compile_setup(
        &payload,
        staging.path(),
        &root,
        &version,
        args.server_signed,
    )?;
    let mut installer =
        tempfile::NamedTempFile::new_in(parent).map_err(|e| format!("暂存安装包: {e}"))?;
    let mut source = std::fs::File::open(compiled).map_err(|e| format!("读取安装包: {e}"))?;
    std::io::copy(&mut source, installer.as_file_mut()).map_err(|e| format!("暂存安装包: {e}"))?;
    installer
        .persist_noclobber(&setup)
        .map_err(|e| format!("发布 {}: {e}", setup.display()))?;
    if let Err(error) = publish_payload(&payload, &out) {
        let _ = std::fs::remove_file(&setup);
        return Err(format!("发布 {}: {error}", out.display()));
    }
    Ok(())
}

fn require_absent(path: &Path) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};

    match path.symlink_metadata() {
        Ok(_) => Err(Error::new(
            ErrorKind::AlreadyExists,
            "已存在，请指定新的发布目录或版本",
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// `--root` 缺省时保持原行为:以编译 xtask 的仓库根查找安装脚本与许可。
fn repository_root(root: &Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(root) = root {
        return Ok(root.clone());
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "找不到仓库根目录".to_string())
}
fn publish_payload(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        use rustix::io::Errno;

        match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
            Ok(()) => return Ok(()),
            // Some mounts, including Windows drives mounted from WSL, lack RENAME_NOREPLACE.
            Err(Errno::INVAL | Errno::OPNOTSUPP | Errno::NOSYS) => {}
            Err(error) => return Err(error.into()),
        }
    }

    require_absent(to)?;
    std::fs::rename(from, to)
}

/// 用 ISCC 在暂存目录编译安装包，验证体积后才发布。
fn compile_setup(
    payload: &Path,
    out_dir: &Path,
    root: &Path,
    version: &semver::Version,
    server_signed: bool,
) -> Result<PathBuf, String> {
    let iscc = iscc_path()?;
    let script = root.join("installer/lueying.iss");
    let setup = out_dir.join(format!("lueying-{version}-setup.exe"));

    let mut command = Command::new(&iscc);
    command
        .arg(format!("/DPayloadDir={}", payload.display()))
        .arg(format!("/DOutDir={}", out_dir.display()))
        .arg(format!("/DVersion={version}"))
        .arg(format!("/DVersionInfo={}", version_info(version)));
    if server_signed {
        command.arg("/DServerSigned=1");
    }
    command.arg(&script);
    let output = command
        .output()
        .map_err(|e| format!("运行 ISCC({}): {e}", iscc.display()))?;
    if !output.status.success() {
        return Err(format!(
            "ISCC 编译失败:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let bytes = std::fs::metadata(&setup)
        .map_err(|e| format!("读取安装包 {}: {e}", setup.display()))?
        .len();
    if bytes > MAX_SETUP_BYTES {
        return Err(format!(
            "安装包 {}: {:.1} MiB 超过体积门禁 {:.1} MiB",
            setup.display(),
            bytes as f64 / (1024.0 * 1024.0),
            MAX_SETUP_BYTES as f64 / (1024.0 * 1024.0)
        ));
    }
    println!(
        "安装包 {}: {:.1} MiB",
        setup.display(),
        bytes as f64 / (1024.0 * 1024.0)
    );
    Ok(setup)
}

/// CI 通过 `LUEYING_ISCC` 指定;本地默认 Inno Setup 7 的安装位置。
fn iscc_path() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("LUEYING_ISCC").map(PathBuf::from) {
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!("LUEYING_ISCC 指向的 {} 不存在", path.display()));
    }
    [
        PathBuf::from(r"C:\Program Files\Inno Setup 7\ISCC.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Inno Setup 7\ISCC.exe"),
    ]
    .into_iter()
    .find(|path| path.is_file())
    .ok_or_else(|| "找不到 ISCC.exe;安装 Inno Setup 7 或设置 LUEYING_ISCC".to_string())
}

/// Inno 的 VersionInfoVersion 只接受最多四段数字;预发布后缀不进资源版本。
fn version_info(version: &semver::Version) -> String {
    format!("{}.{}.{}.0", version.major, version.minor, version.patch)
}

/// 复制并记录大小;源文件名与目标名可以不同。
fn copy_file(
    source: &Path,
    out: &Path,
    name: &str,
    files: &mut Vec<(String, u64)>,
) -> Result<(), String> {
    let target = out.join(name);
    let bytes =
        std::fs::copy(source, &target).map_err(|e| format!("复制 {}: {e}", source.display()))?;
    files.push((name.to_string(), bytes));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> PackArgs {
        parse_pack(&mut args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn root_defaults_to_the_compiled_checkout() {
        let args = parse(&["--bin", "bin", "--data", "data"]);
        let expected = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask has a repository parent")
            .to_path_buf();
        assert_eq!(repository_root(&args.root).unwrap(), expected);
    }

    #[test]
    fn explicit_root_overrides_the_compiled_checkout() {
        let args = parse(&["--root", ".", "--out", "dist/out"]);
        assert_eq!(args.root.as_deref(), Some(Path::new(".")));
        assert_eq!(repository_root(&args.root).unwrap(), PathBuf::from("."));
    }

    #[test]
    fn root_parsing_keeps_other_defaults() {
        let args = parse(&["--root", "checkout"]);
        assert_eq!(args.bin, PathBuf::from("target/release"));
        assert_eq!(args.data, PathBuf::from("data"));
        assert_eq!(args.out, PathBuf::from("dist/lueying"));
        assert_eq!(args.version, env!("CARGO_PKG_VERSION"));
        assert!(!args.allow_missing_data);
        assert!(!args.server_signed);
    }
}
