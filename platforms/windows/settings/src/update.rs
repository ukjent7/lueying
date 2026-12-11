//! 从 GitHub 查询更新，验证发布资源并下载安装包。

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use lueying_ext::manifest::sha256::{self, Digest, Sha256};
use lueying_protocol::version::{self, Version};

use crate::net;
use crate::update_manifest::{self, MANIFEST_NAME};

/// 发布工作流将安装包和 SHA-256 校验文件上传到 GitHub Release。
///
/// 稳定与测试渠道都从分页列表筛选:仓库里还有模型发布(如
/// `rerank-unified-v1`)被 GitHub 标成 Latest,不能直接信 `/releases/latest`。
const API_RELEASES: &str = "https://api.github.com/repos/ukjent7/lueying/releases";
/// GitHub 文档:大多数端点 `per_page` 上限 100,这里取 50 留余量。
const PER_PAGE: usize = 50;
/// 列表按创建时间倒序,新版必在头几页;上限防止分页异常或重复页死循环。
const MAX_PAGES: usize = 5;
const API_TIMEOUT: Duration = Duration::from_secs(15);
const API_LIMIT: u64 = 4 * 1024 * 1024;
const VERIFICATION_TEXT_LIMIT: u64 = 4 * 1024;
const RELEASE_DOWNLOAD: &str = "https://github.com/ukjent7/lueying/releases/download/";

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub notes: String,
    installer_url: String,
    size: u64,
    sha256: String,
}

impl Release {
    /// 单测构造发布元数据;生产路径只由验签/校验流程生成。
    #[cfg(test)]
    pub(crate) fn test(version: &str) -> Self {
        Self {
            version: version.to_string(),
            notes: String::new(),
            installer_url: format!("{RELEASE_DOWNLOAD}v{version}/lueying-{version}-setup.exe"),
            size: 39 * 1024 * 1024,
            sha256: "a".repeat(64),
        }
    }
}

/// 一个通过初筛的 GitHub Release。`tag` 保留原始写法,官方下载地址必须
/// 原样使用它——有的 tag 不带 `v`,不能拿 `v{version}` 重拼。
struct Candidate {
    tag: String,
    version: String,
    parsed: Version,
    /// GitHub 的 prerelease 标记。
    prerelease: bool,
    notes: String,
    assets: Vec<serde_json::Value>,
}

#[derive(Clone, Debug)]
pub enum Check {
    Latest,
    /// 稳定渠道没有正式版更新,而本机是预发布版;建议切到测试渠道。
    LatestPrereleaseOnStable,
    Available(Release),
    /// 仓库里还没有可安装的掠影应用 Release。
    NoRelease,
}

/// 更新渠道;设置页的 `Channel` 在调用前映射成这里的两档。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Stable,
    Beta,
}

impl Channel {
    /// 稳定渠道只收 GitHub 标为正式、且 SemVer 无预发布后缀的版本;
    /// 测试渠道两者都收。两个条件都查,避免发布标记与 tag 不一致时漏判。
    fn accepts(self, candidate: &Candidate) -> bool {
        match self {
            Self::Stable => !candidate.prerelease && candidate.parsed.pre.is_empty(),
            Self::Beta => true,
        }
    }
}

/// 安装目录里 `version.txt` 的版本;开发构建回退到 Cargo 版本。
pub fn current_version() -> String {
    std::fs::read_to_string(install_dir().join("version.txt"))
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

/// 当前可执行文件所在目录。设置窗从这里读 `version.txt`。
pub fn install_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 按渠道查询更新:分页读取 `/releases`,筛出真正的应用安装包,
/// 再按 SemVer 取比当前版本高的最大值。
pub fn check_channel(channel: Channel) -> Result<Check, String> {
    let current = current_version();
    check_channel_with(
        channel,
        &current,
        || collect_candidates(fetch_release_page),
        |candidate| verify_candidate(candidate, fetch_asset),
    )
}

/// 检查更新的纯编排:先校验本机版本,再读取候选并挑选、验证。
///
/// 本机 `version.txt` 非法时直接报错,不能沿用 `is_newer` 的 false 静默
/// 说成「已是最新」;网络与验证闭包只在版本合法后才调用。
fn check_channel_with(
    channel: Channel,
    current: &str,
    load: impl FnOnce() -> Result<Vec<Candidate>, String>,
    verify: impl FnOnce(Candidate) -> Result<Release, String>,
) -> Result<Check, String> {
    let current = version::parse(current)
        .map_err(|error| format!("本机版本号 {current:?} 不是合法 SemVer: {error}"))?;
    let candidates = load()?;
    if candidates.is_empty() {
        return Ok(Check::NoRelease);
    }
    match select_candidate(channel, &current, candidates) {
        Some(candidate) => Ok(Check::Available(verify(candidate)?)),
        None if channel == Channel::Stable && !current.pre.is_empty() => {
            Ok(Check::LatestPrereleaseOnStable)
        }
        None => Ok(Check::Latest),
    }
}

/// 在所有合法应用发布里按渠道过滤,取 SemVer 优先级最高的一个。
fn select_candidate(
    channel: Channel,
    current: &Version,
    candidates: Vec<Candidate>,
) -> Option<Candidate> {
    let mut best: Option<Candidate> = None;
    for candidate in candidates {
        if !channel.accepts(&candidate)
            || candidate.parsed.cmp_precedence(current) != Ordering::Greater
        {
            continue;
        }
        let newer = best
            .as_ref()
            .is_none_or(|best| candidate.parsed.cmp_precedence(&best.parsed) == Ordering::Greater);
        if newer {
            best = Some(candidate);
        }
    }
    best
}

/// 拉取一页 Release;`page` 从 1 开始。
fn fetch_release_page(page: usize) -> Result<Vec<serde_json::Value>, String> {
    let url = format!("{API_RELEASES}?per_page={PER_PAGE}&page={page}");
    let reply = fetch(&url, API_LIMIT)?;
    if !(200..300).contains(&reply.status) {
        return Err(http_error(
            reply.status,
            reply.retry_after.as_deref(),
            reply.rate_remaining.as_deref(),
        ));
    }
    serde_json::from_slice(&reply.body).map_err(|e| format!("解析 GitHub 发布列表: {e}"))
}

/// 分页收集应用发布。短页或整页重复时停止,`MAX_PAGES` 再兜一层上限。
fn collect_candidates(
    mut fetch_page: impl FnMut(usize) -> Result<Vec<serde_json::Value>, String>,
) -> Result<Vec<Candidate>, String> {
    let mut candidates = Vec::new();
    let mut seen_tags = HashSet::new();
    for page in 1..=MAX_PAGES {
        let values = fetch_page(page)?;
        let full_page = values.len() >= PER_PAGE;
        let mut fresh_tags = 0usize;
        for value in values {
            let Some(tag) = value["tag_name"]
                .as_str()
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
            else {
                continue;
            };
            if !seen_tags.insert(tag.to_string()) {
                continue;
            }
            fresh_tags += 1;
            if let Some(candidate) = candidate_from_value(value) {
                candidates.push(candidate);
            }
        }
        // 短页说明到底了;重复页说明 API 没按 page 翻页,立刻停下。
        if !full_page || fresh_tags == 0 {
            break;
        }
    }
    Ok(candidates)
}

fn http_error(status: u16, retry_after: Option<&str>, rate_remaining: Option<&str>) -> String {
    // GitHub 文档的判定:429 是限流;403 只有 Retry-After 存在或
    // X-RateLimit-Remaining == 0 时才是限流,普通 403 不能误导成「稍后再试」。
    let limited =
        status == 429 || (status == 403 && (rate_remaining == Some("0") || retry_after.is_some()));
    if limited {
        return format!("GitHub 接口限流(HTTP {status}){}", retry_hint(retry_after));
    }
    match status {
        403 => "GitHub 拒绝请求(HTTP 403,不是限流);检查网络或代理后再试".into(),
        404 => "GitHub 接口返回 HTTP 404(仓库或资源不存在)".into(),
        _ => format!("GitHub 接口返回 HTTP {status}"),
    }
}

fn retry_hint(retry_after: Option<&str>) -> String {
    match retry_after.and_then(|value| value.trim().parse::<u64>().ok()) {
        Some(seconds) => format!(",请在 {seconds} 秒后重试"),
        None => ",请稍后重试".into(),
    }
}

/// 下载资源的状态码提示:429/403 分别说清,不再一律叫限流。
fn download_http_error(what: &str, status: u16) -> String {
    match status {
        429 => format!("{what}被 GitHub 限流(HTTP 429),请稍后重试"),
        403 => format!("{what}被 GitHub 拒绝(HTTP 403);检查网络或代理后再试"),
        _ => format!("{what}返回 HTTP {status}"),
    }
}

/// 从 Release JSON 初筛真正的应用安装包:跳过 draft、非 SemVer tag、
/// 模型发布和没有安装包/校验材料的条目。
fn candidate_from_value(value: serde_json::Value) -> Option<Candidate> {
    if value["draft"].as_bool().unwrap_or(false) {
        return None;
    }
    let tag = value["tag_name"].as_str()?.trim();
    let parsed = version::parse(tag).ok()?;
    let version = tag.strip_prefix('v').unwrap_or(tag).to_string();
    let assets = value["assets"].as_array()?.clone();
    let setup = format!("lueying-{version}-setup.exe");
    asset_url(&assets, &setup)?;
    let signed = asset_url(&assets, MANIFEST_NAME).is_some()
        && asset_url(&assets, &format!("{MANIFEST_NAME}.sig")).is_some();
    let checksum = asset_url(&assets, &format!("{setup}.sha256")).is_some();
    if !signed && !checksum {
        return None;
    }
    Some(Candidate {
        tag: tag.to_string(),
        version,
        parsed,
        prerelease: value["prerelease"].as_bool().unwrap_or(false),
        notes: value["body"].as_str().unwrap_or("").to_string(),
        assets,
    })
}

fn asset<'a>(assets: &'a [serde_json::Value], name: &str) -> Option<&'a serde_json::Value> {
    assets
        .iter()
        .find(|asset| asset["name"].as_str() == Some(name))
}

fn asset_url<'a>(assets: &'a [serde_json::Value], name: &str) -> Option<&'a str> {
    asset(assets, name)?.get("browser_download_url")?.as_str()
}

fn fetch_asset(name: &str, url: &str, limit: u64) -> Result<Vec<u8>, String> {
    let reply = fetch(url, limit)?;
    if !(200..300).contains(&reply.status) {
        return Err(download_http_error(&format!("下载 {name}"), reply.status));
    }
    Ok(reply.body)
}

fn verify_candidate(
    candidate: Candidate,
    fetch_asset: impl Fn(&str, &str, u64) -> Result<Vec<u8>, String>,
) -> Result<Release, String> {
    let signature_name = format!("{MANIFEST_NAME}.sig");
    if asset(&candidate.assets, &signature_name).is_none() {
        return verify_checksum(candidate, fetch_asset);
    }
    let url = |name| {
        asset_url(&candidate.assets, name)
            .ok_or_else(|| format!("Release {} 缺少 {name}", candidate.version))
    };
    let manifest_url = url(MANIFEST_NAME)?;
    let signature_url = url(&signature_name)?;
    let manifest_body = fetch_asset(
        MANIFEST_NAME,
        manifest_url,
        update_manifest::MAX_MANIFEST_BYTES as u64,
    )?;
    let sig_body = fetch_asset(&signature_name, signature_url, VERIFICATION_TEXT_LIMIT)?;
    let signature = String::from_utf8(sig_body).map_err(|_| "签名文件不是 UTF-8 文本")?;
    let manifest = update_manifest::verify(&manifest_body, &signature)?;
    if manifest.release != candidate.version {
        return Err(format!(
            "清单版本 {} 与 Release 版本 {} 不一致",
            manifest.release, candidate.version
        ));
    }
    let file = manifest.installer(&candidate.version)?;
    if file.size == 0 {
        return Err("安装包大小必须大于 0".into());
    }
    Ok(Release {
        version: candidate.version,
        notes: candidate.notes,
        sha256: file.sha256.to_ascii_lowercase(),
        size: file.size,
        installer_url: file.mirror()?.to_string(),
    })
}

/// 未签名的发布从官方 GitHub 仓库取安装包与校验文件。
fn verify_checksum(
    candidate: Candidate,
    fetch_asset: impl Fn(&str, &str, u64) -> Result<Vec<u8>, String>,
) -> Result<Release, String> {
    let setup = format!("lueying-{}-setup.exe", candidate.version);
    let checksum = format!("{setup}.sha256");
    // 用原始 tag 拼官方地址:带 v 和不带 v 的 tag 都要能通过校验。
    let destination = format!("{RELEASE_DOWNLOAD}{}/{setup}", candidate.tag);
    let checksum_url = format!("{destination}.sha256");
    for (name, canonical) in [(&setup, &destination), (&checksum, &checksum_url)] {
        if asset_url(&candidate.assets, name) != Some(canonical.as_str()) {
            return Err(format!("Release {} 缺少官方资源 {name}", candidate.version));
        }
    }
    let size = asset(&candidate.assets, &setup)
        .and_then(|asset| asset["size"].as_u64())
        .filter(|size| *size > 0)
        .ok_or("安装包大小必须大于 0")?;
    let body = fetch_asset(&checksum, &checksum_url, VERIFICATION_TEXT_LIMIT)?;
    let sha256 = std::str::from_utf8(&body)
        .ok()
        .and_then(|text| text.split_ascii_whitespace().next())
        .filter(|hash| update_manifest::is_sha256_hex(hash))
        .ok_or("SHA-256 文件格式不对")?
        .to_ascii_lowercase();
    Ok(Release {
        version: candidate.version,
        notes: candidate.notes,
        installer_url: destination,
        size,
        sha256,
    })
}

/// 在临时目录下载并验证安装包。调用方在成功启动后保留目录。
pub fn download_installer(release: &Release) -> Result<(tempfile::TempDir, PathBuf), String> {
    let dir = tempfile::Builder::new()
        .prefix("lueying-update-")
        .tempdir()
        .map_err(|e| format!("创建下载目录: {e}"))?;
    let name = format!("lueying-{}-setup.exe", release.version);
    let dest = dir.path().join(name);
    let limit = if release.size > 0 {
        release.size + 1024 * 1024
    } else {
        512 * 1024 * 1024
    };
    let checked = (|| -> Result<(), String> {
        let (status, written, digest) = download_to(&release.installer_url, &dest, limit)?;
        if !(200..300).contains(&status) {
            return Err(download_http_error("下载安装包", status));
        }
        if release.size > 0 && written != release.size {
            return Err(format!("安装包大小不符: {written} != {}", release.size));
        }
        if !digest.eq_ignore_ascii_case(&release.sha256) {
            return Err("安装包 SHA-256 校验失败".into());
        }
        Ok(())
    })();
    match checked {
        Ok(()) => Ok((dir, dest)),
        Err(error) => {
            let _ = std::fs::remove_file(&dest);
            Err(error)
        }
    }
}

pub fn download(url: &str, dest: &Path, expected: u64) -> Result<(), String> {
    // 清单带大小时按它卡上限;没带就给安装包留足余量。
    let limit = if expected > 0 {
        expected
    } else {
        512 * 1024 * 1024
    };
    let checked = (|| -> Result<(), String> {
        let (status, written, _) = download_to(url, dest, limit)?;
        if !(200..300).contains(&status) {
            return Err(download_http_error("下载更新包", status));
        }
        if expected > 0 && written != expected {
            return Err(format!("更新包大小不符: {written} != {expected}"));
        }
        Ok(())
    })();
    if checked.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    checked
}

/// 把 URL 的响应体流式写到 `dest`,同一遍计数并算 SHA-256。
///
/// 返回 HTTP 状态、写入字节数与摘要;非 2xx 不创建文件。安装包与更新
/// 共用这一条下载路径,大文件不经过内存缓冲,也不设整包总时限。
pub(crate) fn download_to(
    url: &str,
    dest: &Path,
    limit: u64,
) -> Result<(u16, u64, String), String> {
    let agent = net::download_agent(url)?;
    let response = match agent.get(url).call() {
        Ok(response) => response,
        Err(ureq::Error::StatusCode(code)) => return Ok((code, 0, String::new())),
        Err(error) => return Err(format!("请求 {url} 失败: {error}")),
    };
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Ok((status, 0, String::new()));
    }
    let mut file = File::create(dest).map_err(|e| format!("创建 {}: {e}", dest.display()))?;
    let mut reader = response
        .into_body()
        .into_with_config()
        .limit(limit)
        .reader();
    let (written, digest) =
        write_hashed(&mut reader, &mut file).map_err(|e| format!("下载 {url}: {e}"))?;
    file.flush()
        .map_err(|e| format!("写入 {}: {e}", dest.display()))?;
    Ok((status, written, digest))
}

/// 把 `reader` 的全部字节写进 `writer`,同一遍计数并算 SHA-256。
fn write_hashed(reader: &mut impl Read, writer: &mut impl Write) -> std::io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut written = 0u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        writer.write_all(&buffer[..read])?;
        hasher.update(&buffer[..read]);
        written += read as u64;
    }
    Ok((written, sha256::hex(hasher.finalize())))
}

/// 供官方扩展中心读取小文件(目录/校验文件)。返回 HTTP 状态与响应体。
pub fn fetch_bytes(url: &str, limit: u64) -> Result<(u16, Vec<u8>), String> {
    // 模型文件可能有几十 MB,走下载档:只限连接、响应头与单次读。
    fetch_with(url, limit, true).map(|reply| (reply.status, reply.body))
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let file = File::open(path).map_err(|e| format!("打开 {}: {e}", path.display()))?;
    let mut reader = std::io::BufReader::new(file);
    lueying_ext::manifest::sha256::sha256_reader(&mut reader)
        .map_err(|e| format!("计算 SHA-256: {e}"))
}

/// 一次 HTTP 应答。非 2xx 也保留下来,调用方才能看到限流响应头。
struct Reply {
    status: u16,
    body: Vec<u8>,
    retry_after: Option<String>,
    rate_remaining: Option<String>,
}

fn fetch(url: &str, limit: u64) -> Result<Reply, String> {
    fetch_with(url, limit, false)
}

fn fetch_with(url: &str, limit: u64, download: bool) -> Result<Reply, String> {
    let agent = if download {
        net::download_agent(url)?
    } else {
        net::api_agent(url, API_TIMEOUT)?
    };
    let result = agent
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .call();
    match result {
        Ok(mut response) => {
            let status = response.status().as_u16();
            let header = |name: &str| {
                response
                    .headers()
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(|value| value.trim().to_string())
            };
            let retry_after = header("Retry-After");
            let rate_remaining = header("X-RateLimit-Remaining");
            let body = response
                .body_mut()
                .with_config()
                .limit(limit)
                .read_to_vec()
                .map_err(|e| format!("读 {url}: {e}"))?;
            Ok(Reply {
                status,
                body,
                retry_after,
                rate_remaining,
            })
        }
        // 兼容仍按错误返回状态码的客户端;此时没有响应头可读。
        Err(ureq::Error::StatusCode(code)) => Ok(Reply {
            status: code,
            body: Vec::new(),
            retry_after: None,
            rate_remaining: None,
        }),
        Err(error) => Err(format!("请求 {url} 失败: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETUP: &str = "lueying-1.2.3-setup.exe";
    const SETUP_URL: &str =
        "https://github.com/ukjent7/lueying/releases/download/v1.2.3/lueying-1.2.3-setup.exe";

    fn candidate() -> serde_json::Value {
        serde_json::json!({
            "tag_name": "v1.2.3",
            "assets": [
                { "name": SETUP, "browser_download_url": SETUP_URL, "size": 123 },
                { "name": format!("{SETUP}.sha256"), "browser_download_url": format!("{SETUP_URL}.sha256") },
                { "name": MANIFEST_NAME, "browser_download_url": "https://example.invalid/manifest" }
            ]
        })
    }

    /// 构造一个带安装包与校验文件的应用 Release;tag 可以是 `v1.2.3`
    /// 或 `1.2.3`。
    fn release_value(tag: &str, prerelease: bool, draft: bool) -> serde_json::Value {
        let version = tag.strip_prefix('v').unwrap_or(tag);
        let setup = format!("lueying-{version}-setup.exe");
        let url = format!("https://github.com/ukjent7/lueying/releases/download/{tag}/{setup}");
        serde_json::json!({
            "tag_name": tag,
            "prerelease": prerelease,
            "draft": draft,
            "body": format!("notes {tag}"),
            "assets": [
                { "name": setup, "browser_download_url": url.clone(), "size": 39 * 1024 * 1024 },
                { "name": format!("{setup}.sha256"), "browser_download_url": format!("{url}.sha256") }
            ]
        })
    }

    /// 模型发布:GitHub 上可能被标成 Latest,但 tag 不是 SemVer,
    /// 也没有应用安装包。
    fn model_value() -> serde_json::Value {
        serde_json::json!({
            "tag_name": "rerank-unified-v1",
            "prerelease": false,
            "draft": false,
            "assets": [
                { "name": "rerank.bin", "browser_download_url": "https://example.invalid/rerank.bin", "size": 1 }
            ]
        })
    }

    fn candidates(values: Vec<serde_json::Value>) -> Vec<Candidate> {
        collect_candidates(|_| Ok(values.clone())).expect("内存分页不会失败")
    }

    fn selected(
        channel: Channel,
        current: &str,
        values: Vec<serde_json::Value>,
    ) -> Option<Candidate> {
        let current = version::parse(current).expect("测试版本合法");
        select_candidate(channel, &current, candidates(values))
    }

    #[test]
    fn unsigned_release_uses_official_installer_and_checksum() {
        let release = verify_candidate(
            candidate_from_value(candidate()).unwrap(),
            |name, url, _| {
                assert_eq!(name, format!("{SETUP}.sha256"));
                assert_eq!(url, format!("{SETUP_URL}.sha256"));
                Ok(format!("{}  {SETUP}", "A".repeat(64)).into_bytes())
            },
        )
        .unwrap();
        assert_eq!(release.installer_url, SETUP_URL);
        assert_eq!(release.size, 123);
        assert_eq!(release.sha256, "a".repeat(64));
    }

    #[test]
    fn unsigned_release_rejects_external_installer_and_invalid_checksum() {
        let mut external = candidate();
        external["assets"][0]["browser_download_url"] = "https://example.invalid/setup.exe".into();
        let error = verify_candidate(candidate_from_value(external).unwrap(), |_, _, _| {
            panic!("拒绝外部地址后不得请求校验文件")
        })
        .unwrap_err();
        assert!(error.contains("缺少官方资源"));

        let error = verify_candidate(candidate_from_value(candidate()).unwrap(), |_, _, _| {
            Ok(b"not a checksum".to_vec())
        })
        .unwrap_err();
        assert!(error.contains("校验") || error.contains("SHA-256"));
    }

    /// 无 `v` 前缀的 tag 必须原样用于官方下载地址;原先硬拼 `v{version}`
    /// 会让这类 release 通不过资产地址校验。
    #[test]
    fn release_without_v_prefix_keeps_raw_tag_in_download_url() {
        let value = release_value("1.2.3", false, false);
        let expected_url =
            "https://github.com/ukjent7/lueying/releases/download/1.2.3/lueying-1.2.3-setup.exe";
        let release = verify_candidate(candidate_from_value(value).unwrap(), |name, url, _| {
            assert_eq!(name, format!("{SETUP}.sha256"));
            assert_eq!(url, format!("{expected_url}.sha256"));
            Ok(format!("{}  {SETUP}", "b".repeat(64)).into_bytes())
        })
        .unwrap();
        assert_eq!(release.installer_url, expected_url);
        assert_eq!(release.version, "1.2.3");
    }

    /// 混入模型 Latest、乱序的 beta.4/beta.9/beta.10:测试渠道取 SemVer 最大值。
    #[test]
    fn beta_channel_ignores_model_latest_and_picks_highest_beta() {
        let values = vec![
            model_value(),
            release_value("v0.3.0-beta.9", true, false),
            release_value("v0.3.0-beta.10", true, false),
            release_value("v0.3.0-beta.4", true, false),
            release_value("v0.2.9", false, false),
        ];
        let best = selected(Channel::Beta, "0.3.0-beta.4", values).expect("有更新的 beta");
        assert_eq!(best.version, "0.3.0-beta.10");
        assert_eq!(best.tag, "v0.3.0-beta.10");
    }

    /// 稳定渠道同时看 GitHub prerelease 标记和 SemVer 预发布后缀。
    #[test]
    fn stable_channel_skips_prereleases_and_drafts() {
        let values = vec![
            model_value(),
            release_value("v0.3.0-beta.10", true, false),
            // 标记与 tag 不一致的两种方向都要挡住。
            release_value("v0.3.0", true, false),
            release_value("v0.3.0-beta.11", false, false),
            release_value("v0.2.9", false, false),
            release_value("v0.4.0", false, true),
        ];
        let best = selected(Channel::Stable, "0.2.0", values).expect("有更新的正式版");
        assert_eq!(best.version, "0.2.9");
    }

    /// 测试渠道兼收预发布与正式版,仍按 SemVer 取最大,不按列表顺序取第一条。
    #[test]
    fn beta_channel_accepts_stable_and_prerelease_but_orders_by_semver() {
        let values = vec![
            release_value("v0.3.0", false, false),
            release_value("v0.4.0-beta.1", true, false),
            release_value("v0.3.0-beta.20", true, false),
        ];
        let best = selected(Channel::Beta, "0.2.0", values).unwrap();
        assert_eq!(best.version, "0.4.0-beta.1");
    }

    /// 只有模型发布/草稿时没有应用发布可装。
    #[test]
    fn model_and_draft_releases_are_not_app_releases() {
        let values = vec![
            model_value(),
            release_value("v0.4.0", false, true),
            serde_json::json!({ "tag_name": "rerank-unified-v2", "assets": [] }),
        ];
        assert!(candidates(values).is_empty());
    }

    /// 本机 version.txt 非法时必须报错,不能静默返回 Latest。
    #[test]
    fn invalid_current_version_is_an_error_before_network() {
        let error = check_channel_with(
            Channel::Stable,
            "dev-build",
            || panic!("版本非法时不应发起网络请求"),
            |_| panic!("版本非法时不应验证发布"),
        )
        .unwrap_err();
        assert!(error.contains("SemVer"), "{error}");
    }

    /// 仓库里一个可安装的应用发布都没有时,不能报「已是最新」。
    #[test]
    fn no_app_release_is_reported_as_no_release() {
        let check = check_channel_with(
            Channel::Stable,
            "0.2.0",
            || Ok(Vec::new()),
            |_| panic!("没有候选时不应验证"),
        )
        .unwrap();
        assert!(matches!(check, Check::NoRelease));
    }

    /// 预发布版在稳定渠道找不到正式版更新时,返回明确的切渠道提示。
    #[test]
    fn prerelease_on_stable_gets_channel_hint() {
        let check = check_channel_with(
            Channel::Stable,
            "0.3.0-beta.4",
            || {
                Ok(candidates(vec![release_value(
                    "v0.3.0-beta.10",
                    true,
                    false,
                )]))
            },
            |_| panic!("没有可安装候选时不应验证"),
        )
        .unwrap();
        assert!(matches!(check, Check::LatestPrereleaseOnStable));
    }

    /// 分页:满页继续,短页停止。
    #[test]
    fn pagination_reads_until_short_page() {
        let mut pages = Vec::new();
        pages.push(
            (1..=PER_PAGE)
                .map(|minor| release_value(&format!("v0.{minor}.0"), false, false))
                .collect::<Vec<_>>(),
        );
        pages.push(vec![release_value("v1.0.0", false, false)]);
        let mut calls = Vec::new();
        let found = collect_candidates(|page| {
            calls.push(page);
            Ok(pages[page - 1].clone())
        })
        .unwrap();
        assert_eq!(calls, vec![1, 2]);
        assert_eq!(found.len(), PER_PAGE + 1);
    }

    /// 分页上限:即使每页都满也不无限翻页。
    #[test]
    fn pagination_stops_at_the_page_cap() {
        let mut calls = Vec::new();
        let found = collect_candidates(|page| {
            calls.push(page);
            Ok((1..=PER_PAGE)
                .map(|minor| release_value(&format!("v{page}.0.{minor}"), false, false))
                .collect())
        })
        .unwrap();
        assert_eq!(calls.len(), MAX_PAGES);
        assert_eq!(found.len(), PER_PAGE * MAX_PAGES);
    }

    /// API 重复返回同一页(忽略 page 参数)时不能死循环。
    #[test]
    fn repeated_page_stops_pagination() {
        let page = (1..=PER_PAGE)
            .map(|minor| release_value(&format!("v0.{minor}.0"), false, false))
            .collect::<Vec<_>>();
        let mut calls = Vec::new();
        collect_candidates(|number| {
            calls.push(number);
            Ok(page.clone())
        })
        .unwrap();
        assert_eq!(calls, vec![1, 2]);
    }

    /// 403/429 与限流响应头:普通 403 不能报成限流。
    #[test]
    fn rate_limit_errors_use_headers() {
        let limited = http_error(403, Some("120"), None);
        assert!(limited.contains("限流"), "{limited}");
        assert!(limited.contains("120"), "{limited}");
        assert!(http_error(403, None, Some("0")).contains("限流"));
        assert!(http_error(429, None, None).contains("限流"));

        let forbidden = http_error(403, None, Some("42"));
        assert!(forbidden.contains("403"), "{forbidden}");
        assert!(forbidden.contains("不是限流"), "{forbidden}");
        assert!(http_error(429, Some("120"), None).contains("120"));
        assert!(!http_error(500, None, None).contains("限流"));
    }

    /// 安装包/校验文件下载的 403 与 429 也要分开说。
    #[test]
    fn download_errors_distinguish_rate_limit_and_forbidden() {
        assert!(download_http_error("下载安装包", 429).contains("限流"));
        let forbidden = download_http_error("下载安装包", 403);
        assert!(forbidden.contains("403"), "{forbidden}");
        assert!(!forbidden.contains("限流"), "{forbidden}");
    }

    /// 流式写盘、计数与哈希必须与 `sha256sum` 的已知答案一致。
    #[test]
    fn hashed_copy_counts_and_digests_in_one_pass() {
        let data = b"abc";
        let mut output = Vec::new();
        let (written, digest) =
            write_hashed(&mut &data[..], &mut output).expect("内存写入不会失败");
        assert_eq!(written, data.len() as u64);
        assert_eq!(output, data);
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn bad_signature_never_uses_unsigned_checksum() {
        let mut signed = candidate();
        let signature = format!("{MANIFEST_NAME}.sig");
        signed["assets"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "name": signature, "browser_download_url": "https://example.invalid/signature"
            }));
        let error = verify_candidate(candidate_from_value(signed).unwrap(), |name, _, _| {
            assert!(name == MANIFEST_NAME || name == signature);
            Ok(b"invalid".to_vec())
        })
        .unwrap_err();
        assert!(error.contains("签名文件"));
    }
}
