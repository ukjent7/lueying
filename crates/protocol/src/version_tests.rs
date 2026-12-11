//! 版本比较的纯逻辑测试;Linux 上直接跑。

use super::*;

#[test]
fn orders_release_versions() {
    assert!(is_newer("0.2.0", "0.1.9"));
    assert!(is_newer("0.2.0", "0.2.0-beta.1"));
    assert!(is_newer("0.2.0-beta.2", "0.2.0-beta.1"));
    assert!(is_newer("v1.0.0", "0.9.9"));
    assert!(!is_newer("0.2.0", "0.2.0"));
    assert!(!is_newer("0.1.0", "0.1.0"));
}

#[test]
fn handles_build_metadata_and_invalid_versions() {
    assert!(is_newer("1.0.1+ci", "1.0.0"));
    assert!(!is_newer("1.0.0+ci", "1.0.0+release"));
    assert!(!is_newer("2.0", "1.0.0"));
}

/// 确定性伪随机数,失败可复现。
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

/// 一个随机版本串:可能带 `v` 前缀、两位或三位核心号、可选预发布。
fn random_version(rng: &mut Rng) -> String {
    let prefix = if rng.below(4) == 0 { "v" } else { "" };
    let core = match rng.below(3) {
        0 => format!("{}.{}.{}", rng.below(3), rng.below(4), rng.below(5)),
        1 => format!("{}.{}", rng.below(3), rng.below(4)),
        _ => format!("{}", rng.below(4)),
    };
    let pre = match rng.below(4) {
        0 => String::new(),
        1 => format!("-rc.{}", rng.below(3)),
        2 => format!("-beta.{}.{}", rng.below(3), rng.below(3)),
        _ => format!("-alpha{}", rng.below(2)),
    };
    format!("{prefix}{core}{pre}")
}

/// SemVer 2.0.0:构建元数据(`+build`)不参与优先级比较。
const BUILDS: [&str; 4] = ["+build", "+exp.sha.5114f85", "+20261031", "+a.b.c-d"];

#[test]
fn build_metadata_never_changes_the_order() {
    let mut rng = Rng::new(0x5e3);
    let mut versions = vec![
        "0.0.0".to_string(),
        "1.2.3".to_string(),
        "1.2.3+build".to_string(),
        "v1.2.3+build.7".to_string(),
        "1.2.3-beta.1".to_string(),
        "1.2.3-beta.1+sha.abc".to_string(),
        "2.0.0-rc.1".to_string(),
        "10.0.0-alpha".to_string(),
    ];
    for _ in 0..40 {
        versions.push(random_version(&mut rng));
    }
    for version in &versions {
        for build in BUILDS {
            let tagged = format!("{version}{build}");
            assert!(
                !is_newer(&tagged, version),
                "{tagged} 只多了构建元数据,不比 {version} 新"
            );
            assert!(
                !is_newer(version, &tagged),
                "{version} 与 {tagged} 只差构建元数据,不能互相判新"
            );
        }
    }
}

#[test]
fn prerelease_ordering_still_holds_with_build_metadata() {
    let cases = [
        ("1.0.0-beta.2+build", "1.0.0-beta.1+build", true),
        ("1.0.0-beta.1+build", "1.0.0-beta.1+other", false),
        ("1.0.0+build", "1.0.0-rc.1+build", true),
        ("1.0.1+ci", "1.0.0+release", true),
    ];
    for (candidate, current, expected) in cases {
        assert_eq!(
            is_newer(candidate, current),
            expected,
            "{candidate} vs {current}"
        );
    }
}
