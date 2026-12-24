//! 版本更新的 SemVer 比较。

pub use semver::Version;
use std::cmp::Ordering;

use crate::CapabilitySet;

/// 线上版本协商后的能力上限。
///
/// 版本号只决定「这套报文有没有个人通道」:当前版本可拿到基础输入与
/// 个人读写位;低于当前版本的旧版本一律降权为仅 CapabilitySet::BASIC_INPUT。
/// [`CapabilitySet::MANAGE`] 永远不由版本协商自动授予,必须另按连接身份与
/// 工具映像白名单单独签发。
///
/// 未知的未来版本按当前版本处理,但管道名与解码结构仍按版本隔离;真正
/// 升级协议时应同步提升 [`crate::PROTOCOL_VERSION`] 并重新审阅这里。
pub const fn negotiated_capabilities(wire_version: u32) -> CapabilitySet {
    if supports_personal_channels(wire_version) {
        CapabilitySet::BASIC_INPUT
            .union(CapabilitySet::PERSONAL_READ)
            .union(CapabilitySet::PERSONAL_WRITE)
    } else {
        CapabilitySet::BASIC_INPUT
    }
}

/// 该线上版本是否支持服务签发的会话票据与个人读写通道。
pub const fn supports_personal_channels(wire_version: u32) -> bool {
    wire_version >= crate::PROTOCOL_VERSION
}

/// 该线上版本是否允许管理能力。管理位还必须另过身份与工具映像校验。
pub const fn supports_management(wire_version: u32) -> bool {
    wire_version >= crate::PROTOCOL_VERSION
}

/// v6 显式版本白名单:只承认现行默认 v5 与 v6。已退役的旧兼容版本不在名单内。
///
/// v6 不再用大于等于当前版本的推断,因为未知的未来版本不能自动
/// 继承个人与管理通道。
pub const WIRE_VERSION_WHITELIST: [u32; 2] = [5, crate::V6_PROTOCOL_VERSION];

/// 这个线上版本是否在显式白名单里。
pub const fn is_known_wire_version(wire_version: u32) -> bool {
    matches!(wire_version, 5 | crate::V6_PROTOCOL_VERSION)
}

/// 是否是独立 v6 线协议。
pub const fn is_v6_wire_version(wire_version: u32) -> bool {
    wire_version == crate::V6_PROTOCOL_VERSION
}

/// 该版本是否可以申领个人读写能力。只有 v6 可以。
pub const fn can_claim_personal_channels(wire_version: u32) -> bool {
    is_v6_wire_version(wire_version)
}

/// 该版本是否可以申领管理能力。只有 v6 可以,且仍须服务端身份校验。
pub const fn can_claim_management(wire_version: u32) -> bool {
    is_v6_wire_version(wire_version)
}

/// 未知线上版本的拒绝原因。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct UnknownWireVersion(pub u32);

impl std::fmt::Display for UnknownWireVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "未知线上协议版本 {}", self.0)
    }
}

impl std::error::Error for UnknownWireVersion {}

/// v6 协商入口:返回该版本允许的服务端能力上限。
///
/// * v5:只有基础输入(现行默认通道,尚未迁 v6);
/// * v6:基础输入 + 个人读写 + 管理上限(实际授予仍要按连接身份与
///   客户端请求求交);
/// * 其他未知版本:显式拒绝,不能按「未来版本」自动放行。
pub const fn negotiate_v6(wire_version: u32) -> Result<CapabilitySet, UnknownWireVersion> {
    match wire_version {
        crate::V6_PROTOCOL_VERSION => Ok(CapabilitySet::SERVER_INTERNAL),
        5 => Ok(CapabilitySet::BASIC_INPUT),
        other => Err(UnknownWireVersion(other)),
    }
}

/// `negotiate_v6` 的别名;能力上限按白名单给出。
pub const fn v6_capability_ceiling(wire_version: u32) -> Result<CapabilitySet, UnknownWireVersion> {
    negotiate_v6(wire_version)
}

/// 线上版本允许的能力上限(仍须由连接实际授予)。
///
/// 当前版本给基础输入、个人读写与管理位;旧协议只给基础输入。管理位即使
/// 出现在上限里,也必须由身份与工具映像校验另行授予,版本协商本身不授权。
pub const fn capability_ceiling(wire_version: u32) -> CapabilitySet {
    let mut caps = negotiated_capabilities(wire_version);
    if is_v6_wire_version(wire_version) {
        caps = caps.union(CapabilitySet::CONTEXT_READ);
    }
    if supports_management(wire_version) {
        caps.union(CapabilitySet::MANAGE)
    } else {
        caps
    }
}

/// 该线上版本是否低于现行默认版本 PROTOCOL_VERSION。
///
/// 这只是数值分类:已退役版本仍返回 true,但不在
/// WIRE_VERSION_WHITELIST 内,negotiate_v6 会拒绝它们。
pub const fn is_legacy_wire(wire_version: u32) -> bool {
    wire_version < crate::PROTOCOL_VERSION
}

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
