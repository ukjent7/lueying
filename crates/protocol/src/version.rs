//! 版本更新的 SemVer 比较。

use semver::Version;
use std::cmp::Ordering;

pub fn is_newer(candidate: &str, current: &str) -> bool {
    fn parse(tag: &str) -> Result<Version, semver::Error> {
        let tag = tag.trim();
        Version::parse(tag.strip_prefix('v').unwrap_or(tag))
    }

    match (parse(candidate), parse(current)) {
        (Ok(candidate), Ok(current)) => candidate.cmp_precedence(&current) == Ordering::Greater,
        _ => false,
    }
}

#[cfg(test)]
#[path = "version_tests.rs"]
mod tests;
