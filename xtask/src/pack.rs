//! 发布打包:装配可执行文件与数据、生成清单与版本号、编 Inno 安装包。
//!
//! `main` 的 `#[path]` 子模块(src 保持扁平)。

use std::path::{Path, PathBuf};
use std::process::Command;

use lueying_core::v1::generation::{Admission, Manifest};

#[derive(Default)]
struct V1Options {
    cli_key: Option<String>,
    env_key: Option<std::ffi::OsString>,
    candidate: bool,
}

impl V1Options {
    fn from_env() -> Self {
        Self {
            env_key: std::env::var_os("LUEYING_V1_PUBLIC_KEY"),
            candidate: std::env::var("LUEYING_V1_ALLOW_CANDIDATE").as_deref() == Ok("1"),
            ..Self::default()
        }
    }

    fn admission(&self) -> Result<Admission, String> {
        let cli = self.cli_key.as_deref();
        let env = self
            .env_key
            .as_ref()
            .map(|s| s.to_str().ok_or("invalid LUEYING_V1_PUBLIC_KEY"))
            .transpose()?;
        if let (Some(cli), Some(env)) = (cli, env)
            && !cli.eq_ignore_ascii_case(env)
        {
            return Err("--v1-public-key conflicts with LUEYING_V1_PUBLIC_KEY".into());
        }
        Admission::configured(cli.or(env), self.candidate).map_err(String::from)
    }
}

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
    v1_release_dir: Option<PathBuf>,
    v1: V1Options,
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
        v1_release_dir: None,
        v1: V1Options::from_env(),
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
            "--v1-release-dir" => args.v1_release_dir = it.next().map(PathBuf::from),
            "--v1-public-key" => args.v1.cli_key = Some(it.next().unwrap_or_default()),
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

const V1_RELEASE_ASSETS: [&str; 3] = ["manifest.json", "base.lyb", "language.lym"];
/// 产品上限是安装包 200 MB;发布目录按当前压缩比约一半折算,只防失控。
const MAX_PAYLOAD_BYTES: u64 = 400 * 1024 * 1024;
const MAX_SETUP_BYTES: u64 = 200 * 1000 * 1000;

struct VerifiedRelease {
    id: u64,
    assets: Vec<(&'static str, Vec<u8>)>,
}
fn verify_release(root: &Path, mode: Admission) -> Result<VerifiedRelease, String> {
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(root).map_err(|e| format!("读取 V1 发布根: {e}"))? {
        let entry = entry.map_err(|e| format!("读取 V1 发布根: {e}"))?;
        if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            let name = entry.file_name();
            if let Ok(n) = name.to_string_lossy().parse::<u64>()
                && n > 0
                && name == std::ffi::OsStr::new(&n.to_string())
            {
                candidates.push((n, entry.path()));
            }
        }
    }
    candidates.sort_by_key(|x| x.0);
    let (generation_id, dir) = candidates.pop().ok_or("V1 发布根缺少规范十进制代号目录")?;
    let read = |name: &str, max: u64| -> Result<Vec<u8>, String> {
        use std::io::Read;
        let file = std::fs::File::open(dir.join(name)).map_err(|e| format!("{name}: {e}"))?;
        let mut data = Vec::new();
        file.take(max + 1)
            .read_to_end(&mut data)
            .map_err(|e| format!("{name}: {e}"))?;
        if data.len() as u64 > max {
            return Err(format!("{name} too large"));
        }
        Ok(data)
    };

    let [manifest_name, base_name, language_name] = V1_RELEASE_ASSETS;
    let raw = read(manifest_name, 65536)?;
    let (manifest, sig) = match mode {
        Admission::Release(key) => {
            let sig = read("manifest.sig", 64)?;
            (Manifest::release(&raw, &sig, key)?, Some(sig))
        }
        Admission::UnsignedCandidate => (Manifest::unsigned_candidate(&dir, &raw)?, None),
    };
    manifest.check_directory(&generation_id.to_string())?;
    let base = read(base_name, 536870912)?;
    let language = read(language_name, 536870912)?;
    manifest.load(&base, &language)?;

    Ok(VerifiedRelease {
        id: generation_id,
        assets: V1_RELEASE_ASSETS
            .into_iter()
            .zip([raw, base, language])
            .chain(sig.map(|bytes| ("manifest.sig", bytes)))
            .collect(),
    })
}
fn copy_v1_release(
    root: &Path,
    payload: &Path,
    mode: Admission,
    files: &mut Vec<(String, u64)>,
) -> Result<(), String> {
    let VerifiedRelease {
        id: generation_id,
        assets,
    } = verify_release(root, mode)?;
    let dest = payload.join(format!("v1/{generation_id}"));
    std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
    for (name, bytes) in assets {
        std::fs::write(dest.join(name), &bytes).map_err(|e| e.to_string())?;
        files.push((format!("v1/{generation_id}/{name}"), bytes.len() as u64));
    }
    Ok(())
}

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

    let releases = args.v1_release_dir.unwrap_or_else(|| args.data.join("v1"));
    if !args.allow_missing_data
        || releases.exists()
        || args.v1.cli_key.is_some()
        || args.v1.env_key.is_some()
    {
        copy_v1_release(&releases, &payload, args.v1.admission()?, &mut files)?;
    } else {
        println!("调试包不含 V1 发布代，启动时需指定 LUEYING_V1_RELEASE");
    }
    let root = repository_root(&args.root)?;
    let license = root.join("LICENSE");
    if license.exists() {
        copy_file(&license, &payload, "LICENSE", &mut files)?;
    }
    let licenses = payload.join("licenses");
    std::fs::create_dir_all(&licenses).map_err(|e| format!("创建 {}: {e}", licenses.display()))?;
    let apache_license = root.join("licenses/Apache-2.0.txt");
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
词频来自 Ultra-FineWeb(Apache-2.0)、FineWeb-2(ODC-By)、LCCC(MIT)、Common Crawl 与 Steam 简中评论(无上游许可证,仅取词频),\
读音来自 pinyin-data、phrase-pinyin-data(MIT)与 CC-CEDICT(CC BY-SA 4.0);\
新词候选的词形来自万象词库(CC BY 4.0,作者 amzxyz,https://github.com/amzxyz/rime-wanxiang)\
与白霜词库(GPL-3.0,https://github.com/gaboolic/rime-frost),词频与读音不取自这两者。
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
        payload.join("v1").is_dir(),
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

pub(crate) struct VerifyAssetsArgs {
    v1: V1Options,
    dir: PathBuf,
}

pub(crate) fn parse_verify_assets(it: &mut impl Iterator<Item = String>) -> VerifyAssetsArgs {
    let mut args = VerifyAssetsArgs {
        v1: V1Options::from_env(),
        dir: PathBuf::from("dist/lueying"),
    };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--v1-public-key" => args.v1.cli_key = Some(it.next().unwrap_or_default()),
            "--dir" => {
                if let Some(dir) = it.next() {
                    args.dir = PathBuf::from(dir);
                }
            }
            other => {
                eprintln!("未知参数: {other}");
                std::process::exit(2);
            }
        }
    }
    args
}

pub(crate) fn verify_assets(args: VerifyAssetsArgs) -> Result<(), String> {
    let mode = args.v1.admission()?;
    let release = verify_release(&args.dir.join("v1"), mode)?;
    let label = match mode {
        Admission::Release(_) => "签名发布代",
        Admission::UnsignedCandidate => "未签名候选代",
    };
    println!("V1 {label} {} 校验通过", release.id);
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
    v1_build: bool,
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
    if v1_build {
        command.arg("/DV1Build=1");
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
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建 {}: {e}", parent.display()))?;
    }
    let bytes =
        std::fs::copy(source, &target).map_err(|e| format!("复制 {}: {e}", source.display()))?;
    files.push((name.to_string(), bytes));
    Ok(())
}

#[cfg(test)]
#[path = "c1_pack.rs"]
mod c1_pack;

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn parse(args: &[&str]) -> PackArgs {
        parse_pack(&mut args.iter().map(|arg| arg.to_string()))
    }

    fn signed_v1(
        root: &Path,
        id: &str,
        experimental: bool,
        release_allowed: bool,
    ) -> (String, SigningKey) {
        let dir = root.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let base = b"base bytes";
        let language = b"language bytes";
        std::fs::write(dir.join("base.lyb"), base).unwrap();
        std::fs::write(dir.join("language.lym"), language).unwrap();
        let digest =
            |b: &[u8]| lueying_core::v1::generation::hex(&lueying_core::v1::calibration::sha(b));
        let manifest = serde_json::json!({
            "compatibility": "v1-clean-bmp", "generation": "11".repeat(16),
            "generation_id": id.parse::<u64>().unwrap(), "experimental": experimental,
            "release_allowed": release_allowed,
            "files": {"base.lyb": {"sha256": digest(base)}, "language.lym": {"sha256": digest(language)}}
        });
        let raw = serde_json::to_vec(&manifest).unwrap();
        let key = SigningKey::from_bytes(&[7u8; 32]);
        std::fs::write(dir.join("manifest.json"), &raw).unwrap();
        std::fs::write(dir.join("manifest.sig"), key.sign(&raw).to_bytes()).unwrap();
        (
            key.verifying_key()
                .to_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            key,
        )
    }

    #[test]
    fn copy_v1_release_rejects_signed_placeholder_assets() {
        let root = tempfile::tempdir().unwrap();
        let (pubkey, _) = signed_v1(root.path(), "7", false, true);
        let payload = root.path().join("payload");
        let mut files = Vec::new();
        assert!(
            copy_v1_release(
                root.path(),
                &payload,
                Admission::configured(Some(&pubkey), false).unwrap(),
                &mut files
            )
            .is_err()
        );
        assert!(files.is_empty());
        assert!(!payload.exists());
    }

    #[test]
    fn copy_v1_release_rejects_bad_signature_and_noncanonical_dirs() {
        for (id, experimental, allowed) in
            [("0", false, true), ("01", false, true), ("2", true, false)]
        {
            let root = tempfile::tempdir().unwrap();
            let (mut pubkey, _) = signed_v1(root.path(), id, experimental, allowed);
            if id == "2" {
                pubkey = "00".repeat(32);
            }
            let mut files = Vec::new();
            assert!(
                copy_v1_release(
                    root.path(),
                    root.path().join("payload").as_path(),
                    Admission::configured(Some(&pubkey), false).unwrap(),
                    &mut files
                )
                .is_err()
            );
        }
        let root = tempfile::tempdir().unwrap();
        let (pubkey, _) = signed_v1(root.path(), "3", false, true);
        std::fs::write(root.path().join("3/manifest.sig"), [0u8; 64]).unwrap();
        assert!(
            copy_v1_release(
                root.path(),
                &root.path().join("payload"),
                Admission::configured(Some(&pubkey), false).unwrap(),
                &mut Vec::new()
            )
            .is_err()
        );
        let root = tempfile::tempdir().unwrap();
        let (pubkey, _) = signed_v1(root.path(), "4", false, true);
        std::fs::write(root.path().join("4/base.lyb"), b"tampered").unwrap();
        let error = copy_v1_release(
            root.path(),
            &root.path().join("payload"),
            Admission::configured(Some(&pubkey), false).unwrap(),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(!error.is_empty());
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

    fn verify_parse(args: &[&str]) -> VerifyAssetsArgs {
        parse_verify_assets(&mut args.iter().map(|arg| arg.to_string()))
    }

    /// 清单参数解析与默认目录。
    #[test]
    fn verify_assets_args_parse() {
        assert_eq!(verify_parse(&[]).dir, PathBuf::from("dist/lueying"));
        assert_eq!(
            verify_parse(&["--dir", "out/payload"]).dir,
            PathBuf::from("out/payload")
        );
    }
}
