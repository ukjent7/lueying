//! 挑覆盖升级测试用的「上一个已发布版本」。
//!
//! 发版门禁会下载上一个已发布的安装包,先装旧版再覆盖升级。可老安装包可能
//! 自身就装不起来:beta.4 的 `--sign-server` 在 Windows PowerShell 5.1 里
//! 找不到 `Cert:` 盘(1bc601f0 才显式加载证书 provider),而已发布的字节改
//! 不了,拿它当升级源测的是旧包的缺陷,不是本版本的升级能力。
//!
//! 所以门禁用一条「起跑线」声明能升级的最小旧版本,思路与 MSI `Upgrade` 表
//! 的 `VersionMin` 一致:安装器只承诺从某个下界之上的版本升级,不承诺支持
//! 全部历史版本。顺序比较交给 `semver` crate,不要字符串比大小——`beta.10`
//! 会被排到 `beta.9` 前面。
//!
//! `main` 的 `#[path]` 子模块(src 保持扁平)。

use std::io::Read;
use std::path::{Path, PathBuf};

use semver::Version;
use serde_json::Value;

pub(crate) struct UpgradeBaseArgs {
    releases: Option<PathBuf>,
    min: String,
    current: String,
}

pub(crate) fn parse_upgrade_base(it: &mut impl Iterator<Item = String>) -> UpgradeBaseArgs {
    let mut args = UpgradeBaseArgs {
        releases: None,
        min: String::new(),
        current: String::new(),
    };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--releases" => args.releases = it.next().map(PathBuf::from),
            "--min" => args.min = it.next().unwrap_or(args.min),
            "--current" => args.current = it.next().unwrap_or(args.current),
            other => {
                eprintln!("未知参数: {other}");
                std::process::exit(2);
            }
        }
    }
    args
}

/// 打印选中的 tag;没有可用旧版本时打印空行,让门禁跳过覆盖升级。
pub(crate) fn upgrade_base(args: UpgradeBaseArgs) -> Result<(), String> {
    let min = tag_version(&args.min)
        .ok_or_else(|| format!("--min 需要形如 0.3.0-beta.9 的版本: {}", args.min))?;
    let current = tag_version(&args.current)
        .ok_or_else(|| format!("--current 需要形如 v0.3.0-beta.9 的标签: {}", args.current))?;
    let text = read_releases(args.releases.as_deref())?;
    let value = parse_releases(&text)?;
    match select(&value, &current, &min)? {
        Some(tag) => {
            println!("{tag}");
            Ok(())
        }
        None => {
            if current < min {
                eprintln!("当前版本 {current} 早于起跑线 {min},这条版本线不做覆盖升级测试");
            } else {
                eprintln!("起跑线 {min} 之上没有带安装包的已发布版本");
            }
            Ok(())
        }
    }
}

fn read_releases(path: Option<&Path>) -> Result<String, String> {
    match path {
        Some(path) if path != Path::new("-") => {
            std::fs::read_to_string(path).map_err(|error| format!("读 {}: {error}", path.display()))
        }
        _ => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|error| format!("读标准输入: {error}"))?;
            Ok(text)
        }
    }
}

/// PowerShell 的 `-Encoding utf8` 在旧版里带 BOM,而 `serde_json` 不认,先去掉。
fn parse_releases(text: &str) -> Result<Value, String> {
    serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|error| format!("解析 Release 列表: {error}"))
}

/// `v0.3.0-beta.9` 与 `0.3.0-beta.9` 都接受;非版本标签(如 `rerank-unified-v1`)返回 `None`。
fn tag_version(tag: &str) -> Option<Version> {
    Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()
}

struct Candidate {
    tag: String,
    version: Version,
    published: String,
}

/// 选最新的已发布版本:草稿、非版本标签、当前标签、起跑线以下、没有安装包的
/// 都排除;`published_at` 新的优先,同一时刻再按版本号定序。
fn select(releases: &Value, current: &Version, min: &Version) -> Result<Option<String>, String> {
    if current < min {
        return Ok(None);
    }
    let pages = releases
        .as_array()
        .ok_or("Release 列表必须是 JSON 数组(gh api --paginate --slurp 的输出)")?;
    let mut candidates = Vec::new();
    let mut pending: Vec<&Value> = pages.iter().collect();
    while let Some(item) = pending.pop() {
        // 分页的 --slurp 输出是「页数组」,逐层摊平。
        if let Some(page) = item.as_array() {
            pending.extend(page.iter());
            continue;
        }
        let Some(release) = item.as_object() else {
            return Err("Release 列表里出现了非对象条目".into());
        };
        if release.get("draft").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(tag) = release.get("tag_name").and_then(Value::as_str) else {
            continue;
        };
        let Some(version) = tag_version(tag) else {
            continue;
        };
        if version == *current || version < *min {
            continue;
        }
        let Some(published) = release.get("published_at").and_then(Value::as_str) else {
            continue;
        };
        if !has_setup(release.get("assets"), &version) {
            continue;
        }
        candidates.push(Candidate {
            tag: tag.to_string(),
            version,
            published: published.to_string(),
        });
    }
    candidates.sort_by(|a, b| {
        b.published
            .cmp(&a.published)
            .then_with(|| b.version.cmp(&a.version))
    });
    Ok(candidates.into_iter().next().map(|candidate| candidate.tag))
}

fn has_setup(assets: Option<&Value>, version: &Version) -> bool {
    let want = format!("lueying-{version}-setup.exe");
    assets.and_then(Value::as_array).is_some_and(|assets| {
        assets
            .iter()
            .any(|asset| asset.get("name").and_then(Value::as_str) == Some(want.as_str()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, published: &str, draft: bool, with_setup: bool) -> Value {
        let assets = if with_setup {
            serde_json::json!([{ "name": format!("lueying-{}-setup.exe", tag.trim_start_matches('v')) }])
        } else {
            serde_json::json!([{ "name": "lueying_tsf.dll" }])
        };
        serde_json::json!({
            "tag_name": tag,
            "published_at": published,
            "draft": draft,
            "assets": assets,
        })
    }

    fn select_tags(releases: Vec<Value>, current: &str, min: &str) -> Option<String> {
        let value = Value::Array(releases);
        select(
            &value,
            &tag_version(current).unwrap(),
            &tag_version(min).unwrap(),
        )
        .unwrap()
    }

    const FLOOR: &str = "0.3.0-beta.9";

    #[test]
    fn picks_the_newest_published_release() {
        let picked = select_tags(
            vec![
                release("v0.3.0-beta.9", "2026-12-11T00:00:00Z", false, true),
                release("v0.3.0-beta.10", "2026-12-12T00:00:00Z", false, true),
            ],
            "v0.3.0-beta.11",
            FLOOR,
        );
        assert_eq!(picked.as_deref(), Some("v0.3.0-beta.10"));
    }

    #[test]
    fn releases_below_the_floor_are_never_used() {
        let picked = select_tags(
            vec![release(
                "v0.3.0-beta.4",
                "2026-12-20T00:00:00Z",
                false,
                true,
            )],
            "v0.3.0-beta.10",
            FLOOR,
        );
        assert_eq!(picked, None);
    }

    #[test]
    fn prerelease_numbers_compare_numerically_not_as_text() {
        // 字符串比较会把 beta.2 排在 beta.10 之后,这里必须选 beta.10。
        let picked = select_tags(
            vec![
                release("v0.3.0-beta.2", "2026-12-12T00:00:00Z", false, true),
                release("v0.3.0-beta.10", "2026-12-11T00:00:00Z", false, true),
            ],
            "v0.3.0-beta.11",
            FLOOR,
        );
        assert_eq!(picked.as_deref(), Some("v0.3.0-beta.10"));
    }

    #[test]
    fn drafts_are_not_published_installers() {
        let picked = select_tags(
            vec![release(
                "v0.3.0-beta.10",
                "2026-12-12T00:00:00Z",
                true,
                true,
            )],
            "v0.3.0-beta.11",
            FLOOR,
        );
        assert_eq!(picked, None);
    }

    #[test]
    fn releases_without_the_setup_asset_are_skipped() {
        let picked = select_tags(
            vec![release(
                "v0.3.0-beta.10",
                "2026-12-12T00:00:00Z",
                false,
                false,
            )],
            "v0.3.0-beta.11",
            FLOOR,
        );
        assert_eq!(picked, None);
    }

    #[test]
    fn non_version_tags_are_skipped() {
        let picked = select_tags(
            vec![
                release("rerank-unified-v1", "2026-12-12T00:00:00Z", false, true),
                release("ppocr-v0.1.0", "2026-12-12T00:00:00Z", false, true),
            ],
            "v0.3.0-beta.11",
            FLOOR,
        );
        assert_eq!(picked, None);
    }

    #[test]
    fn the_release_being_built_is_never_its_own_upgrade_source() {
        let picked = select_tags(
            vec![release(
                "v0.3.0-beta.10",
                "2026-12-12T00:00:00Z",
                false,
                true,
            )],
            "v0.3.0-beta.10",
            FLOOR,
        );
        assert_eq!(picked, None);
    }

    #[test]
    fn paginated_pages_are_flattened() {
        let value = serde_json::json!([
            [release(
                "v0.3.0-beta.9",
                "2026-12-11T00:00:00Z",
                false,
                true
            )],
            [release(
                "v0.3.0-beta.10",
                "2026-12-12T00:00:00Z",
                false,
                true
            )],
        ]);
        let picked = select(
            &value,
            &tag_version("v0.3.0-beta.11").unwrap(),
            &tag_version(FLOOR).unwrap(),
        )
        .unwrap();
        assert_eq!(picked.as_deref(), Some("v0.3.0-beta.10"));
    }

    #[test]
    fn a_version_line_below_the_floor_skips_instead_of_erroring() {
        // 0.2.x 维护线:起跑线在 0.3.0-beta.9,不能把更新的 0.3 包当「上一个版本」。
        let text = r#"[]"#;
        let releases: Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            select(
                &releases,
                &tag_version("v0.2.15").unwrap(),
                &tag_version(FLOOR).unwrap()
            )
            .unwrap(),
            None
        );
        assert!(tag_version("v0.2.15").unwrap() < tag_version(FLOOR).unwrap());
    }

    #[test]
    fn non_array_input_is_an_error() {
        let releases = serde_json::json!({ "message": "Bad credentials" });
        assert!(
            select(
                &releases,
                &tag_version("v0.3.0-beta.10").unwrap(),
                &tag_version(FLOOR).unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn a_utf8_bom_from_set_content_is_tolerated() {
        let parsed = parse_releases("\u{feff}[]").expect("带 BOM 的 JSON 要能解析");
        assert_eq!(parsed, serde_json::json!([]));
    }
}
