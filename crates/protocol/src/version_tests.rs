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

/// 版本发现把非法 tag 与非法本机版本分开处理:解析失败必须是明确错误,
/// 不能被 `is_newer` 的 false 吞成「已是最新」。
#[test]
fn parse_accepts_v_prefix_and_rejects_non_semver() {
    assert_eq!(parse(" v1.2.3 ").unwrap().to_string(), "1.2.3");
    assert_eq!(parse("0.3.0-beta.4").unwrap().pre.as_str(), "beta.4");
    assert!(parse("rerank-unified-v1").is_err());
    assert!(parse("0.3").is_err());
    assert!(parse("").is_err());
}

#[test]
fn prerelease_detection_ignores_invalid_tags() {
    assert!(is_prerelease("v0.3.0-beta.4"));
    assert!(is_prerelease("0.3.0-rc.1+build"));
    assert!(!is_prerelease("0.3.0"));
    assert!(!is_prerelease("rerank-unified-v1"));
    assert!(!is_prerelease(""));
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

#[test]
fn legacy_wire_versions_negotiate_basic_input_only() {
    use crate::CapabilitySet;

    for version in [0, 1, 2] {
        let caps = negotiated_capabilities(version);
        assert!(
            caps.contains(CapabilitySet::BASIC_INPUT),
            "v{version} 必须能打字"
        );
        assert!(
            !caps.contains(CapabilitySet::PERSONAL_READ),
            "v{version} 不得读个人证据"
        );
        assert!(
            !caps.contains(CapabilitySet::PERSONAL_WRITE),
            "v{version} 不得写个人证据或学习"
        );
        assert!(!caps.contains(CapabilitySet::MANAGE), "v{version} 不得管理");
        assert!(is_legacy_wire(version));
        assert!(!supports_personal_channels(version));
        assert!(!supports_management(version));
        assert_eq!(capability_ceiling(version), CapabilitySet::BASIC_INPUT);
    }

    // 当前版本拿到基础输入与个人读写;管理仍必须单独授权。
    let current = negotiated_capabilities(crate::PROTOCOL_VERSION);
    assert!(current.contains(CapabilitySet::BASIC_INPUT));
    assert!(current.contains(CapabilitySet::PERSONAL_READ));
    assert!(current.contains(CapabilitySet::PERSONAL_WRITE));
    assert!(!current.contains(CapabilitySet::MANAGE));
    assert!(!is_legacy_wire(crate::PROTOCOL_VERSION));
    assert!(supports_personal_channels(crate::PROTOCOL_VERSION));
    assert!(supports_management(crate::PROTOCOL_VERSION));
    let ceiling = capability_ceiling(crate::PROTOCOL_VERSION);
    assert!(ceiling.contains(CapabilitySet::MANAGE));
    assert!(ceiling.contains(CapabilitySet::PERSONAL_WRITE));
}

#[test]
fn every_defined_capability_bit_is_independent() {
    use crate::CapabilitySet;

    let all = [
        CapabilitySet::BASIC_INPUT,
        CapabilitySet::PERSONAL_READ,
        CapabilitySet::PERSONAL_WRITE,
        CapabilitySet::MANAGE,
        CapabilitySet::CONTEXT_READ,
    ];
    for (index, left) in all.iter().enumerate() {
        for (other, right) in all.iter().enumerate() {
            if index == other {
                assert!(left.contains(*right));
                continue;
            }
            assert!(
                !left.contains(*right),
                "能力位 {} 不能蕴含 {} 位",
                left.bits(),
                right.bits(),
            );
        }
    }
    assert_eq!(
        CapabilitySet::SERVER_INTERNAL,
        all.into_iter()
            .fold(CapabilitySet::NONE, CapabilitySet::union)
    );
    assert!(
        CapabilitySet::from_bits(0b10_0000).is_none(),
        "未定义位必须拒绝"
    );
}

#[test]
fn v6_wire_whitelist_is_explicit_and_unknown_versions_are_rejected() {
    use crate::V6_PROTOCOL_VERSION;

    assert_eq!(
        WIRE_VERSION_WHITELIST,
        [5, V6_PROTOCOL_VERSION],
        "白名单只承认 v5/v6;旧兼容版本已退役"
    );
    let version = 5;
    assert!(is_known_wire_version(version));
    assert!(!is_v6_wire_version(version));
    assert!(!can_claim_personal_channels(version));
    assert!(!can_claim_management(version));
    assert_eq!(negotiate_v6(version), Ok(CapabilitySet::BASIC_INPUT));
    assert_eq!(
        v6_capability_ceiling(version),
        Ok(CapabilitySet::BASIC_INPUT)
    );
    for version in [0, 1, 2, 3, 4, 7, 8, u32::MAX] {
        assert!(
            !is_known_wire_version(version),
            "v{version} 不在显式白名单里"
        );
        assert_eq!(
            negotiate_v6(version),
            Err(UnknownWireVersion(version)),
            "未知版本必须拒绝,不能按未来版本放行"
        );
    }
    assert!(is_known_wire_version(V6_PROTOCOL_VERSION));
    assert!(is_v6_wire_version(V6_PROTOCOL_VERSION));
    assert!(can_claim_personal_channels(V6_PROTOCOL_VERSION));
    assert!(can_claim_management(V6_PROTOCOL_VERSION));
    let v6 = negotiate_v6(V6_PROTOCOL_VERSION).expect("v6");
    assert!(v6.contains(CapabilitySet::BASIC_INPUT));
    assert!(v6.contains(CapabilitySet::PERSONAL_READ));
    assert!(v6.contains(CapabilitySet::PERSONAL_WRITE));
    assert!(v6.contains(CapabilitySet::MANAGE));
    assert_eq!(v6, CapabilitySet::SERVER_INTERNAL);
}

#[test]
fn v6_negotiation_and_production_ticket_entry_agree() {
    use crate::V6Ticket;

    let all = CapabilitySet::SERVER_INTERNAL;
    let v6 = negotiate_v6(crate::V6_PROTOCOL_VERSION).expect("v6 ceiling");
    let ticket =
        V6Ticket::issued_for_wire(crate::V6_PROTOCOL_VERSION, 9, 10, 11, all).expect("v6 可签发");
    assert_eq!(ticket.capability_mask, v6);
    assert!(ticket.allows(CapabilitySet::PERSONAL_READ));
    assert!(ticket.allows(CapabilitySet::PERSONAL_WRITE));
    assert!(ticket.allows(CapabilitySet::MANAGE));

    // v5 只能拿到基础输入:即使调用方声称全部能力也不能提权。
    let v5 = V6Ticket::issued_for_wire(5, 9, 10, 11, all).expect("v5 仍可打基础字");
    assert_eq!(v5.capability_mask, CapabilitySet::BASIC_INPUT);
    assert!(!v5.allows(CapabilitySet::PERSONAL_WRITE));
    assert!(!v5.allows(CapabilitySet::MANAGE));

    // 未知版本连服务端票都不签发。
    assert!(V6Ticket::issued_for_wire(7, 9, 10, 11, all).is_none());
    assert!(V6Ticket::issued_for_wire(0, 9, 10, 11, all).is_none());
    assert!(V6Ticket::issued_for_wire(3, 9, 10, 11, all).is_none());
    assert!(V6Ticket::issued_for_wire(4, 9, 10, 11, all).is_none());
}
