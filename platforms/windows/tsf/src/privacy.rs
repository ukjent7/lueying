//! 输入范围隐私探测结果的三态映射。
//!
//! Win32 探测细节在 `context_probe`;这里只保留平台无关的判定与 v5 三态
//! 线路映射,让 Linux 上也能直接单测 fail-closed 行为。

/// `ITfInputScope` 探测结果。读取失败、异常或 panic 都归入 `Unknown`。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ProbePrivacy {
    /// 探测不可信:不读取宿主正文、不采集,线上按受限状态发送。
    #[default]
    Unknown,
    /// 普通输入范围。
    Normal,
    /// 密码/无痕/显式私密范围。
    Private,
}

impl ProbePrivacy {
    /// `None` 表示读取失败或结果异常,必须按 `Unknown` 处理。
    pub(crate) fn from_scope(result: Option<bool>) -> Self {
        match result {
            Some(false) => Self::Normal,
            Some(true) => Self::Private,
            None => Self::Unknown,
        }
    }

    /// 是否允许读取并上报宿主正文。只有确认普通范围才允许。
    pub(crate) fn reads_host(self) -> bool {
        matches!(self, Self::Normal)
    }

    /// 映射为 v5 三态线路值;`Unknown` 原样发送,不伪装成普通范围。
    pub(crate) fn wire(self) -> lueying_protocol::WirePrivacyState {
        match self {
            Self::Unknown => lueying_protocol::WirePrivacyState::Unknown,
            Self::Normal => lueying_protocol::WirePrivacyState::Normal,
            Self::Private => lueying_protocol::WirePrivacyState::Private,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_or_untrusted_probe_is_unknown_and_never_reads_host() {
        assert_eq!(ProbePrivacy::from_scope(None), ProbePrivacy::Unknown);
        assert_eq!(ProbePrivacy::default(), ProbePrivacy::Unknown);
        assert!(!ProbePrivacy::Unknown.reads_host());
    }

    #[test]
    fn only_confirmed_normal_scope_reads_host() {
        assert_eq!(ProbePrivacy::from_scope(Some(false)), ProbePrivacy::Normal);
        assert!(ProbePrivacy::Normal.reads_host());
        assert_eq!(
            ProbePrivacy::Normal.wire(),
            lueying_protocol::WirePrivacyState::Normal
        );

        assert_eq!(ProbePrivacy::from_scope(Some(true)), ProbePrivacy::Private);
        assert!(!ProbePrivacy::Private.reads_host());
        assert_eq!(
            ProbePrivacy::Private.wire(),
            lueying_protocol::WirePrivacyState::Private
        );
    }

    #[test]
    fn v5_wire_keeps_unknown_unknown_and_never_reads_host() {
        assert_eq!(
            ProbePrivacy::Unknown.wire(),
            lueying_protocol::WirePrivacyState::Unknown
        );
        assert_eq!(
            ProbePrivacy::Private.wire(),
            lueying_protocol::WirePrivacyState::Private
        );
        for privacy in [ProbePrivacy::Unknown, ProbePrivacy::Private] {
            assert!(!privacy.reads_host(), "{privacy:?} 不得读取宿主正文");
        }
    }
}
