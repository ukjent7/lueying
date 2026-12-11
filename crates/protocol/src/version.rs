//! 版本更新的 SemVer 比较。

pub use semver::Version;
use std::cmp::Ordering;

/// 解析带可选 `v` 前缀的 SemVer 版本号;前后空白忽略。
///
/// 发布 tag、安装目录里的 `version.txt` 与安装包文件名都走这一条规则。
/// 失败时返回 semver 的可读原因,调用方不要把它当成「没有更新」。
pub fn parse(tag: &str) -> Result<Version, semver::Error> {
    let tag = tag.trim();
    Version::parse(tag.strip_prefix('v').unwrap_or(tag))
}

/// 版本号是否带预发布后缀(如 `0.3.0-beta.4`);非法版本返回 false。
pub fn is_prerelease(tag: &str) -> bool {
    parse(tag).is_ok_and(|version| !version.pre.is_empty())
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse(candidate), parse(current)) {
        (Ok(candidate), Ok(current)) => candidate.cmp_precedence(&current) == Ordering::Greater,
        _ => false,
    }
}

#[cfg(test)]
#[path = "version_tests.rs"]
mod tests;
