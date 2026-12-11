//! 从 GitHub 查询更新，验证发布资源并下载安装包。

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use lueying_ext::manifest::sha256::{self, Digest, Sha256};
use lueying_protocol::version::is_newer;

use crate::net;
use crate::update_manifest::{self, MANIFEST_NAME};

/// 发布工作流将安装包和 SHA-256 校验文件上传到 GitHub Release。
const API_LATEST: &str = "https://api.github.com/repos/ukjent7/lueying/releases/latest";
/// 测试渠道要看到预发布,latest 接口只回正式版,这里取最近 20 条。
const API_RELEASES: &str = "https://api.github.com/repos/ukjent7/lueying/releases?per_page=20";
const API_LIMIT: u64 = 2 * 1024 * 1024;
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

struct Candidate {
    version: String,
    notes: String,
    assets: Vec<serde_json::Value>,
}

#[derive(Clone, Debug)]
pub enum Check {
    Latest,
    Available(Release),
    /// 仓库还没有任何 Release。
    NoRelease,
}

/// 更新渠道;设置页的 `Channel` 在调用前映射成这里的两档。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Stable,
    Beta,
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

/// 按渠道查询更新。稳定渠道看 latest(不含预发布);测试渠道看最近
/// 20 条 Release(含预发布),取首个比当前新的——列表按时间倒序,
/// 首条就是 GitHub 上的最新版,版本号比较兜底乱序。
pub fn check_channel(channel: Channel) -> Result<Check, String> {
    let current = current_version();
    match channel {
        Channel::Stable => {
            let Some(candidate) = latest_release()? else {
                return Ok(Check::NoRelease);
            };
            if is_newer(&candidate.version, &current) {
                Ok(Check::Available(verify_candidate(candidate, fetch_asset)?))
            } else {
                Ok(Check::Latest)
            }
        }
        Channel::Beta => {
            let candidates = releases_list()?;
            if candidates.is_empty() {
                return Ok(Check::NoRelease);
            }
            match candidates
                .into_iter()
                .find(|c| is_newer(&c.version, &current))
            {
                Some(candidate) => Ok(Check::Available(verify_candidate(candidate, fetch_asset)?)),
                None => Ok(Check::Latest),
            }
        }
    }
}

fn latest_release() -> Result<Option<Candidate>, String> {
    let (status, body) = fetch(API_LATEST, API_LIMIT)?;
    if status == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&status) {
        return Err(http_error(status));
    }
    let value = serde_json::from_slice(&body).map_err(|e| format!("解析 GitHub 响应: {e}"))?;
    candidate_from_value(value).map(Some)
}

fn releases_list() -> Result<Vec<Candidate>, String> {
    let (status, body) = fetch(API_RELEASES, API_LIMIT)?;
    if !(200..300).contains(&status) {
        return Err(http_error(status));
    }
    let list: Vec<serde_json::Value> =
        serde_json::from_slice(&body).map_err(|e| format!("解析 GitHub 响应: {e}"))?;
    Ok(list
        .into_iter()
        .filter_map(|value| {
            let candidate = candidate_from_value(value).ok()?;
            let setup = format!("lueying-{}-setup.exe", candidate.version);
            asset_url(&candidate.assets, &setup)?;
            Some(candidate)
        })
        .collect())
}

fn http_error(status: u16) -> String {
    if status == 403 {
        "GitHub 接口限流,请稍后再试".into()
    } else {
        format!("GitHub 接口返回 HTTP {status}")
    }
}

fn candidate_from_value(mut value: serde_json::Value) -> Result<Candidate, String> {
    let tag = value["tag_name"]
        .as_str()
        .ok_or("GitHub 响应缺少 tag_name")?;
    let version = normalize_version(tag);
    let notes = value["body"].as_str().unwrap_or("").to_string();
    let assets = serde_json::from_value(value["assets"].take())
        .map_err(|error| format!("解析 GitHub 发布资源: {error}"))?;
    Ok(Candidate {
        version,
        notes,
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
    let (status, body) = fetch(url, limit)?;
    if !(200..300).contains(&status) {
        return Err(format!("下载 {name} 返回 HTTP {status}"));
    }
    Ok(body)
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
    let destination = format!("{RELEASE_DOWNLOAD}v{}/{setup}", candidate.version);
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
        let (status, written, digest) = download_to(
            &release.installer_url,
            &dest,
            limit,
            Duration::from_secs(60),
        )?;
        if !(200..300).contains(&status) {
            return Err(format!("下载安装包返回 HTTP {status}"));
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
        let (status, written, _) = download_to(url, dest, limit, Duration::from_secs(60))?;
        if !(200..300).contains(&status) {
            return Err(format!("下载更新包返回 HTTP {status}"));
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
/// 共用这一条下载路径,大文件不经过内存缓冲。
pub(crate) fn download_to(
    url: &str,
    dest: &Path,
    limit: u64,
    timeout: Duration,
) -> Result<(u16, u64, String), String> {
    let agent = net::agent(url, timeout)?;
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
    Ok((written, sha256::hex(&hasher.finalize())))
}

/// 供官方扩展中心读取小文件(目录/校验文件)。返回 HTTP 状态与响应体。
pub fn fetch_bytes(url: &str, limit: u64) -> Result<(u16, Vec<u8>), String> {
    // 模型文件可能有几十 MB,用下载档的 60 秒接收超时。
    fetch_with(url, limit, true)
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let file = File::open(path).map_err(|e| format!("打开 {}: {e}", path.display()))?;
    let mut reader = std::io::BufReader::new(file);
    lueying_ext::manifest::sha256::sha256_reader(&mut reader)
        .map_err(|e| format!("计算 SHA-256: {e}"))
}

fn normalize_version(tag: &str) -> String {
    let tag = tag.trim();
    tag.strip_prefix('v').unwrap_or(tag).to_string()
}

fn fetch(url: &str, limit: u64) -> Result<(u16, Vec<u8>), String> {
    fetch_with(url, limit, false)
}

fn fetch_with(url: &str, limit: u64, download: bool) -> Result<(u16, Vec<u8>), String> {
    let timeout = Duration::from_secs(if download { 60 } else { 15 });
    let result = net::agent(url, timeout)?
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .call();
    match result {
        Ok(mut response) => {
            let status = response.status().as_u16();
            let body = response
                .body_mut()
                .with_config()
                .limit(limit)
                .read_to_vec()
                .map_err(|e| format!("读 {url}: {e}"))?;
            Ok((status, body))
        }
        // 非 2xx 只要状态码,调用方按状态判断,与成功响应走同一条路径。
        Err(ureq::Error::StatusCode(code)) => Ok((code, Vec::new())),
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
