//! 发布打包:装配可执行文件与数据、生成清单与版本号、编 Inno 安装包。
//!
//! `main` 的 `#[path]` 子模块(src 保持扁平)。

use std::path::{Path, PathBuf};
use std::process::Command;

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use lueying_ext::manifest::sha256::sha256_reader;
use lueying_ranking::features::FEATURE_SCHEMA_VERSION;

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
    v1_public_key: Option<String>,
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
        v1_public_key: None,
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
            "--v1-public-key" => args.v1_public_key = it.next(),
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
#[path = "../../platforms/windows/server/src/asset_catalog.rs"]
#[allow(dead_code)]
mod catalog;
use catalog::{
    AssetRequirement, ID_RANK_FAST, ID_RANK_FUSION, PRODUCTION_ASSETS, V1_RELEASE_ASSETS,
};

/// 正式资产清单文件名(与可执行文件同目录)。
const ASSETS_MANIFEST: &str = "assets-manifest.json";
/// 清单结构版本,与 `platforms/windows/server/src/asset_manifest.rs` 对齐。
const ASSETS_MANIFEST_SCHEMA: u64 = 1;
/// 模型兼容组:不同组的主词典/模型不能混装。
const ASSETS_COMPAT_GROUP: &str = "lueying-assets-v1";

/// 发布体积门禁:只带词典后发布目录约 80 MiB、安装包约 25 MB。
/// 产品上限是安装包 200 MB;发布目录按当前压缩比约一半折算,只防失控。
const MAX_PAYLOAD_BYTES: u64 = 400 * 1024 * 1024;
const MAX_SETUP_BYTES: u64 = 200 * 1000 * 1000;

fn copy_assets(
    data: &Path,
    payload: &Path,
    allow_missing_data: bool,
    files: &mut Vec<(String, u64)>,
) -> Result<(), String> {
    for &(_, name, requirement, _) in PRODUCTION_ASSETS {
        let source = [data.join(name), data.join("rerank").join(name)]
            .into_iter()
            .find(|path| path.is_file());
        match source {
            Some(source) => copy_file(&source, payload, name, files)?,
            None if requirement != AssetRequirement::Required || allow_missing_data => {
                println!("警告: 缺少 {} 数据文件 {name},跳过", requirement.as_str())
            }
            None => return Err(format!("缺少数据文件 {name}")),
        }
    }

    Ok(())
}

fn copy_v1_release(
    root: &Path,
    payload: &Path,
    key_text: &str,
    files: &mut Vec<(String, u64)>,
) -> Result<(), String> {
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
    let hex_to_bytes = |s: &str| -> Result<Vec<u8>, String> {
        if s.len() != 64 {
            return Err("V1 公钥必须是 32 字节十六进制".into());
        }
        (0..32)
            .map(|i| {
                u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
                    .map_err(|_| "V1 公钥不是十六进制".to_string())
            })
            .collect()
    };
    let key = VerifyingKey::from_bytes(
        &hex_to_bytes(key_text)?
            .try_into()
            .map_err(|_| "V1 公钥长度无效")?,
    )
    .map_err(|e| format!("V1 公钥无效: {e}"))?;
    let raw =
        std::fs::read(dir.join("manifest.json")).map_err(|e| format!("读取 V1 manifest: {e}"))?;
    let sig = Signature::from_slice(
        &std::fs::read(dir.join("manifest.sig")).map_err(|e| format!("读取 V1 签名: {e}"))?,
    )
    .map_err(|e| format!("V1 签名无效: {e}"))?;
    key.verify(&raw, &sig)
        .map_err(|_| "V1 manifest 签名校验失败".to_string())?;
    let m: serde_json::Value =
        serde_json::from_slice(&raw).map_err(|e| format!("解析 V1 manifest: {e}"))?;
    let generation_ok = m["generation"]
        .as_str()
        .map(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or(false);
    let layout_id_ok = m["generation_id"]
        .as_u64()
        .map_or(true, |n| n == generation_id);
    if m["release_allowed"] != true
        || m["experimental"] == true
        || !matches!(
            m["compatibility"].as_str(),
            Some("v1-qrich-bmp" | "v1-clean-bmp")
        )
        || !generation_ok
        || !layout_id_ok
    {
        return Err("V1 发布包兼容性、实验状态或 generation_id 不符合发布契约".into());
    }
    for name in V1_RELEASE_ASSETS {
        let src = dir.join(name);
        if !src.is_file() {
            return Err(format!("V1 发布包缺少 {name}"));
        }
        if *name != "manifest.json" && *name != "manifest.sig" {
            let meta = &m["files"][*name];
            let expected = meta["sha256"]
                .as_str()
                .ok_or(format!("V1 {name} 缺少 sha256"))?;
            let got = sha256_reader(std::fs::File::open(&src).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            if got != expected {
                return Err(format!("V1 {name} SHA-256 不匹配"));
            }
        }
        copy_file(&src, payload, &format!("v1/{generation_id}/{name}"), files)?;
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
    copy_assets(&args.data, &payload, args.allow_missing_data, &mut files)?;
    if args.v1_release_dir.is_some() != args.v1_public_key.is_some() {
        return Err("--v1-release-dir 与 --v1-public-key 必须同时提供".into());
    }
    if let (Some(dir), Some(key)) = (&args.v1_release_dir, &args.v1_public_key) {
        copy_v1_release(dir, &payload, key, &mut files)?;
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
    write_assets_manifest(&payload, &mut files)?;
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
        args.v1_release_dir.is_some(),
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

/// 生成正式资产清单 `assets-manifest.json`。
///
/// 摘要与长度取自已写进 payload 的字节,保证清单校验的就是要发出去的文件。
/// 没有主词典(本地调试 `--allow-missing-data`)时不生成清单:运行时看到
/// `missing`,完全按旧发布包的逐文件探测路径工作。
fn write_assets_manifest(payload: &Path, files: &mut Vec<(String, u64)>) -> Result<(), String> {
    if !payload.join("main.pyd4").is_file() {
        println!("警告: 没有 main.pyd4,跳过 {ASSETS_MANIFEST}(运行时按旧发布包探测)");
        return Ok(());
    }
    let mut assets = Vec::new();
    let mut dict_digest = String::new();
    for &(id, name, requirement, degrade) in PRODUCTION_ASSETS {
        let path = payload.join(name);
        if !path.is_file() {
            continue;
        }
        let file =
            std::fs::File::open(&path).map_err(|e| format!("读取 {}: {e}", path.display()))?;
        let sha256 =
            sha256_reader(file).map_err(|e| format!("计算 {} 摘要: {e}", path.display()))?;
        let bytes = std::fs::metadata(&path)
            .map_err(|e| format!("读取 {} 大小: {e}", path.display()))?
            .len();
        if name == "main.pyd4" {
            dict_digest = sha256.clone();
        }
        let mut entry = serde_json::json!({
            "id": id,
            "path": name,
            "requirement": requirement.as_str(),
            "degrade": degrade.as_str(),
            "bytes": bytes,
            "sha256": sha256,
        });
        if matches!(id, ID_RANK_FAST | ID_RANK_FUSION) {
            entry["feature_schema"] = serde_json::json!(FEATURE_SCHEMA_VERSION);
        }
        assets.push(entry);
    }
    let count = assets.len();
    // 词表版本用主词典内容指纹:词表一变就变,不靠手填。
    let vocab_version = format!("pyd4-{}", dict_digest.get(..16).unwrap_or(&dict_digest));
    let manifest = serde_json::json!({
        "schema_version": ASSETS_MANIFEST_SCHEMA,
        // 运行时只认自己的 crate 版本(`server_version` 同源),不认发布标签;
        // 这里写同一个版本,避免「标签 0.3.0 / 二进制 0.1.0」被误判为不兼容。
        "min_runtime_version": env!("CARGO_PKG_VERSION"),
        "feature_schema": FEATURE_SCHEMA_VERSION,
        "vocab_version": vocab_version,
        "compat_group": ASSETS_COMPAT_GROUP,
        "assets": assets,
    });
    let bytes =
        serde_json::to_vec_pretty(&manifest).map_err(|e| format!("生成 {ASSETS_MANIFEST}: {e}"))?;
    std::fs::write(payload.join(ASSETS_MANIFEST), &bytes)
        .map_err(|e| format!("写 {ASSETS_MANIFEST}: {e}"))?;
    files.push((ASSETS_MANIFEST.to_string(), bytes.len() as u64));
    println!("正式资产清单 {ASSETS_MANIFEST}: {count} 个资产");
    Ok(())
}

pub(crate) struct VerifyAssetsArgs {
    dir: PathBuf,
}

pub(crate) fn parse_verify_assets(it: &mut impl Iterator<Item = String>) -> VerifyAssetsArgs {
    let mut args = VerifyAssetsArgs {
        dir: PathBuf::from("dist/lueying"),
    };
    while let Some(a) = it.next() {
        match a.as_str() {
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

/// 一条资产的校验结果(只给诊断输出用)。
#[derive(Debug, PartialEq, Eq)]
struct AssetVerifyStatus {
    id: String,
    requirement: String,
    status: &'static str,
}

/// `verify-assets`:校验目录里清单声明的全部资产。
///
/// 必需资产缺失、损坏或清单结构非法返回错误;可选/推荐资产按清单里的
/// 允许降级行为继续(退出码 0),打印降级摘要。
pub(crate) fn verify_assets(args: VerifyAssetsArgs) -> Result<(), String> {
    let dir = std::path::absolute(&args.dir)
        .map_err(|e| format!("解析目录 {}: {e}", args.dir.display()))?;
    let statuses = verify_assets_dir(&dir)?;
    let mut verified = 0;
    let mut degraded = 0;
    for status in &statuses {
        println!("{} {}: {}", status.requirement, status.id, status.status);
        if status.status == "verified" {
            verified += 1;
        } else {
            degraded += 1;
        }
    }
    if degraded == 0 {
        println!("资产清单校验通过: {verified} 个资产全部匹配");
    } else {
        println!("资产清单降级通过: {verified} 个匹配, {degraded} 个按允许降级行为缺失或损坏");
    }
    Ok(())
}

/// 校验清单与目录里的每个资产;结构非法或必需资产不可用时拒绝。
fn verify_assets_dir(dir: &Path) -> Result<Vec<AssetVerifyStatus>, String> {
    let path = dir.join(ASSETS_MANIFEST);
    let bytes = std::fs::read(&path).map_err(|e| format!("读取 {}: {e}", path.display()))?;
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("解析 {ASSETS_MANIFEST}: {e}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| format!("{ASSETS_MANIFEST} 不是对象"))?;
    let schema = object
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| format!("{ASSETS_MANIFEST} 缺少 schema_version"))?;
    if schema != ASSETS_MANIFEST_SCHEMA {
        return Err(format!(
            "资产清单结构版本 {schema} 不受支持(需要 {ASSETS_MANIFEST_SCHEMA})"
        ));
    }
    let feature_schema = object
        .get("feature_schema")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| format!("{ASSETS_MANIFEST} 缺少 feature_schema"))?;
    if feature_schema != u64::from(FEATURE_SCHEMA_VERSION) {
        return Err(format!(
            "资产清单特征表版本 {feature_schema} 与运行时 {FEATURE_SCHEMA_VERSION} 不一致"
        ));
    }
    let min_runtime = object
        .get("min_runtime_version")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("{ASSETS_MANIFEST} 缺少 min_runtime_version"))?;
    if !valid_version(min_runtime) {
        return Err(format!("资产清单 min_runtime_version 无效: {min_runtime}"));
    }
    if object
        .get("compat_group")
        .and_then(serde_json::Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(format!("{ASSETS_MANIFEST} 缺少 compat_group"));
    }
    let assets = object
        .get("assets")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| format!("{ASSETS_MANIFEST} 缺少 assets"))?;
    if assets.is_empty() {
        return Err("资产清单没有任何资产".into());
    }
    let mut ids = std::collections::HashSet::new();
    let mut paths = std::collections::HashSet::new();
    let mut has_main_dict = false;
    let mut statuses = Vec::with_capacity(assets.len());
    for asset in assets {
        let field = |key: &str| asset.get(key).and_then(serde_json::Value::as_str);
        let id = field("id")
            .filter(|id| !id.is_empty())
            .ok_or("资产缺少 id")?;
        let name = field("path").ok_or_else(|| format!("资产 {id} 缺少 path"))?;
        let requirement =
            field("requirement").ok_or_else(|| format!("资产 {id} 缺少 requirement"))?;
        let degrade = field("degrade").ok_or_else(|| format!("资产 {id} 缺少 degrade"))?;
        let sha256 = field("sha256").ok_or_else(|| format!("资产 {id} 缺少 sha256"))?;
        if !ids.insert(id) {
            return Err(format!("资产清单重复的逻辑 ID: {id}"));
        }
        if !is_safe_asset_path(name) {
            return Err(format!("资产 {id} 的路径不安全: {name}"));
        }
        if !paths.insert(name) {
            return Err(format!("资产清单重复的物理文件名: {name}"));
        }
        if !is_lower_sha256(sha256) {
            return Err(format!("资产 {id} 的 SHA-256 不是 64 位小写十六进制"));
        }
        if !matches!(requirement, "required" | "recommended" | "optional") {
            return Err(format!("资产 {id} 的必需级别未知: {requirement}"));
        }
        if !matches!(
            degrade,
            "refuse" | "fallback_scalar" | "fallback_deterministic"
        ) {
            return Err(format!("资产 {id} 的降级行为未知: {degrade}"));
        }
        let bytes = asset
            .get("bytes")
            .and_then(serde_json::Value::as_u64)
            .filter(|bytes| *bytes > 0)
            .ok_or_else(|| format!("资产 {id} 的字节长度无效"))?;
        if id == "main-dict-v4" {
            has_main_dict = true;
        }
        let status = check_asset(dir, name, bytes, sha256);
        if requirement == "required" && status != "verified" {
            return Err(format!("必需资产 {id} 不可用: {status}"));
        }
        statuses.push(AssetVerifyStatus {
            id: id.to_string(),
            requirement: requirement.to_string(),
            status,
        });
    }
    if !has_main_dict {
        return Err("资产清单缺少必需资产: main-dict-v4".into());
    }
    Ok(statuses)
}

/// 单个资产的状态:存在、长度、摘要。
fn check_asset(dir: &Path, name: &str, bytes: u64, sha256: &str) -> &'static str {
    let path = dir.join(name);
    let Ok(metadata) = std::fs::metadata(&path) else {
        return "missing";
    };
    if !metadata.is_file() {
        return "missing";
    }
    if metadata.len() != bytes {
        return "corrupt";
    }
    let Ok(file) = std::fs::File::open(&path) else {
        return "corrupt";
    };
    match sha256_reader(file) {
        Ok(digest) if digest == sha256 => "verified",
        Ok(_) | Err(_) => "corrupt",
    }
}

/// 资产只允许与清单同目录的平坦文件名。
fn is_safe_asset_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 128
        && path != "."
        && !path.contains("..")
        && path
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn is_lower_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 点分数字版本;预发布后缀不参与比较。
fn valid_version(text: &str) -> bool {
    let core = text.split(['-', '+']).next().unwrap_or_default();
    !core.is_empty()
        && core
            .split('.')
            .all(|piece| !piece.is_empty() && piece.bytes().all(|b| b.is_ascii_digit()))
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
        let digest = |b: &[u8]| sha256_reader(std::io::Cursor::new(b)).unwrap();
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
    fn copy_v1_release_verifies_signature_and_layout() {
        let root = tempfile::tempdir().unwrap();
        let (pubkey, _) = signed_v1(root.path(), "7", false, true);
        let payload = root.path().join("payload");
        let mut files = Vec::new();
        copy_v1_release(root.path(), &payload, &pubkey, &mut files).unwrap();
        for name in ["manifest.json", "manifest.sig", "base.lyb", "language.lym"] {
            let p = payload.join("v1/7").join(name);
            assert!(p.is_file());
            assert_eq!(
                std::fs::read(p).unwrap(),
                std::fs::read(root.path().join("7").join(name)).unwrap()
            );
            assert!(files.iter().any(|(n, _)| n == &format!("v1/7/{name}")));
        }
        assert!(!payload.join("v1/7/v1/7").exists());
    }

    #[test]
    fn copy_v1_release_rejects_bad_signature_flags_and_noncanonical_dirs() {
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
                    &pubkey,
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
                &pubkey,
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
            &pubkey,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(error.contains("SHA-256"));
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

    fn payload_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lueying-pack-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn verify_parse(args: &[&str]) -> VerifyAssetsArgs {
        parse_verify_assets(&mut args.iter().map(|arg| arg.to_string()))
    }

    fn write_payload(dir: &Path, files: &[(&str, &[u8])]) {
        for (name, bytes) in files {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
    }

    #[test]
    fn production_asset_catalog_matches_package() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let source = data.path();
        let mut files = Vec::new();
        assert!(copy_assets(source, dir.path(), false, &mut files).is_err());
        std::fs::write(source.join("main.pyd4"), b"dict").unwrap();
        copy_assets(source, dir.path(), false, &mut files).unwrap();
        assert_eq!(files.len(), 1);

        let rerank = source.join("rerank");
        std::fs::create_dir(&rerank).unwrap();
        let installer = include_str!("../../installer/lueying.iss");
        for &(_, name, _, _) in PRODUCTION_ASSETS {
            let prefix = format!("Source: \"{{#PayloadDir}}\\{name}\";");
            assert!(
                installer.lines().any(|line| line.starts_with(&prefix)),
                "{name}"
            );
            let parent = if name.starts_with("rerank-") {
                &rerank
            } else {
                source
            };
            std::fs::write(parent.join(name), name).unwrap();
        }
        copy_assets(source, dir.path(), false, &mut Vec::new()).unwrap();
        write_assets_manifest(dir.path(), &mut Vec::new()).unwrap();
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join(ASSETS_MANIFEST)).unwrap())
                .unwrap();
        let assets = manifest["assets"].as_array().unwrap();
        assert_eq!(assets.len(), PRODUCTION_ASSETS.len());
        let mut ids = std::collections::HashSet::new();
        let mut paths = std::collections::HashSet::new();
        for (entry, &(id, path, level, fallback)) in assets.iter().zip(PRODUCTION_ASSETS) {
            assert!(ids.insert(id) && paths.insert(path));
            assert_eq!(entry["id"], id);
            assert_eq!(entry["path"], path);
            assert_eq!(entry["requirement"], level.as_str());
            assert_eq!(entry["degrade"], fallback.as_str());
        }
        for id in [
            catalog::ID_RERANK_HEAD,
            catalog::ID_RERANK_BIDIRECTIONAL,
            catalog::ID_RERANK_BIDIRECTIONAL_TRANSFORMER,
        ] {
            assert!(
                assets
                    .iter()
                    .any(|a| a["id"] == id && a["requirement"] == "optional")
            );
        }
    }

    /// 合法发布包:清单从 payload 字节生成,校验全绿。
    #[test]
    fn verify_assets_accepts_a_legal_package() {
        let dir = payload_dir("legal");
        write_payload(
            &dir,
            &[
                ("main.pyd4", b"main-dict-bytes"),
                ("collocation.bin", b"collocation-bytes"),
                ("rank-fast-v1.bin", b"rank-fast-bytes"),
            ],
        );
        let mut files = Vec::new();
        write_assets_manifest(&dir, &mut files).unwrap();
        assert!(
            files.iter().any(|(name, _)| name == ASSETS_MANIFEST),
            "清单要计入发布文件列表"
        );

        let statuses = verify_assets_dir(&dir).expect("合法包必须通过");
        assert_eq!(statuses.len(), 3);
        assert!(statuses.iter().all(|status| status.status == "verified"));

        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join(ASSETS_MANIFEST)).unwrap()).unwrap();
        assert_eq!(manifest["schema_version"], 1);
        assert_eq!(manifest["feature_schema"], FEATURE_SCHEMA_VERSION);
        assert_eq!(manifest["compat_group"], ASSETS_COMPAT_GROUP);
        assert_eq!(manifest["min_runtime_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(manifest["assets"][0]["id"], "main-dict-v4");
        assert_eq!(manifest["assets"][0]["path"], "main.pyd4");
        assert_eq!(manifest["assets"][0]["requirement"], "required");
        assert_eq!(manifest["assets"][0]["degrade"], "refuse");
        // 训练排序模型携带特征表版本。
        let rank = manifest["assets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|asset| asset["id"] == "rank-fast-v1")
            .expect("rank-fast-v1 应在清单里");
        assert_eq!(rank["feature_schema"], FEATURE_SCHEMA_VERSION);

        let _ = std::fs::remove_dir_all(dir);
    }

    /// 篡改字节或长度不符:必需资产被拒。
    #[test]
    fn verify_assets_rejects_tampered_bytes() {
        let dir = payload_dir("tampered");
        write_payload(
            &dir,
            &[
                ("main.pyd4", b"main-dict-bytes"),
                ("conditional.bin", b"conditional-bytes"),
            ],
        );
        let mut files = Vec::new();
        write_assets_manifest(&dir, &mut files).unwrap();
        verify_assets_dir(&dir).expect("先确认基准包通过");

        // 同长度篡改。
        std::fs::write(dir.join("main.pyd4"), b"main-dict-bytez").unwrap();
        let error = verify_assets_dir(&dir).expect_err("必需资产篡改必须拒绝");
        assert!(error.contains("main-dict-v4"), "{error}");

        // 截断。
        std::fs::write(dir.join("main.pyd4"), b"main").unwrap();
        let error = verify_assets_dir(&dir).expect_err("必需资产截断必须拒绝");
        assert!(error.contains("main-dict-v4"), "{error}");

        let _ = std::fs::remove_dir_all(dir);
    }

    /// 缺少必需资产:拒绝。
    #[test]
    fn verify_assets_rejects_missing_required_asset() {
        let dir = payload_dir("missing-required");
        write_payload(&dir, &[("main.pyd4", b"main-dict-bytes")]);
        let mut files = Vec::new();
        write_assets_manifest(&dir, &mut files).unwrap();
        std::fs::remove_file(dir.join("main.pyd4")).unwrap();
        let error = verify_assets_dir(&dir).expect_err("主词典缺失必须拒绝");
        assert!(error.contains("main-dict-v4"), "{error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 缺少可选资产:按允许的降级行为继续。
    #[test]
    fn verify_assets_accepts_missing_optional_assets() {
        let dir = payload_dir("missing-optional");
        write_payload(
            &dir,
            &[
                ("main.pyd4", b"main-dict-bytes"),
                ("conditional.bin", b"conditional-bytes"),
                ("conditional.lyci", b"conditional-index"),
            ],
        );
        let mut files = Vec::new();
        write_assets_manifest(&dir, &mut files).unwrap();
        std::fs::remove_file(dir.join("conditional.bin")).unwrap();
        std::fs::write(dir.join("conditional.lyci"), b"bad").unwrap();

        let statuses = verify_assets_dir(&dir).expect("可选资产缺失或损坏不阻断发布");
        let conditional = statuses
            .iter()
            .find(|status| status.id == "conditional-v1")
            .expect("条件模型应在清单里");
        assert_eq!(conditional.status, "missing");
        let index = statuses
            .iter()
            .find(|status| status.id == "conditional-index-v1")
            .expect("条件索引应在清单里");
        assert_eq!(index.status, "corrupt");

        let _ = std::fs::remove_dir_all(dir);
    }

    /// 路径穿越、重复 ID 与非法摘要:清单本身就被拒绝。
    #[test]
    fn verify_assets_rejects_unsafe_manifests() {
        let dir = payload_dir("unsafe");
        write_payload(&dir, &[("main.pyd4", b"main-dict-bytes")]);
        let mut files = Vec::new();
        write_assets_manifest(&dir, &mut files).unwrap();
        let original: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join(ASSETS_MANIFEST)).unwrap()).unwrap();

        let mut escaped = original.clone();
        escaped["assets"][0]["path"] = "../main.pyd4".into();
        std::fs::write(
            dir.join(ASSETS_MANIFEST),
            serde_json::to_vec(&escaped).unwrap(),
        )
        .unwrap();
        let error = verify_assets_dir(&dir).expect_err("路径穿越必须拒绝");
        assert!(error.contains("不安全"), "{error}");

        let mut duplicate = original.clone();
        let first = duplicate["assets"][0].clone();
        duplicate["assets"].as_array_mut().unwrap().push(first);
        std::fs::write(
            dir.join(ASSETS_MANIFEST),
            serde_json::to_vec(&duplicate).unwrap(),
        )
        .unwrap();
        let error = verify_assets_dir(&dir).expect_err("重复 ID 必须拒绝");
        assert!(error.contains("重复"), "{error}");

        let mut bad_hash = original.clone();
        bad_hash["assets"][0]["sha256"] = "ABC".into();
        std::fs::write(
            dir.join(ASSETS_MANIFEST),
            serde_json::to_vec(&bad_hash).unwrap(),
        )
        .unwrap();
        let error = verify_assets_dir(&dir).expect_err("非法摘要必须拒绝");
        assert!(error.contains("SHA-256"), "{error}");

        let _ = std::fs::remove_dir_all(dir);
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

    /// 安全路径与版本格式的边界。
    #[test]
    fn asset_paths_and_versions_are_checked() {
        for path in ["main.pyd4", "rank-fast-v1.bin", "conditional.lyci"] {
            assert!(is_safe_asset_path(path), "{path} 应合法");
        }
        for path in [
            "",
            "..",
            "../main.pyd4",
            "..\\main.pyd4",
            "/etc/passwd",
            "C:\\main.pyd4",
            "nested/main.pyd4",
        ] {
            assert!(!is_safe_asset_path(path), "{path} 应被拒绝");
        }
        assert!(is_lower_sha256(&"a".repeat(64)));
        assert!(!is_lower_sha256(&"A".repeat(64)));
        assert!(!is_lower_sha256("abc"));
        assert!(valid_version("0.3.0"));
        assert!(valid_version("0.3.0-beta.10"));
        assert!(!valid_version("v0.3.0"));
        assert!(!valid_version(""));
    }
}
