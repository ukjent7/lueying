//! 范围判定独立于 Win32 回调。缺少属性、属性损坏和明确私密是不同的证据。
use lueying_protocol::CapabilitySet as Caps;
pub(crate) use lueying_protocol::WirePrivacyState as ProbePrivacy;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Scope {
    Missing,
    Invalid,
    Normal,
    Private,
}

impl Scope {
    // Windows InputScope 数值。只接受已定义的普通标签，私密标签优先于其它所有值。
    pub fn classify(tags: impl IntoIterator<Item = i32>) -> Self {
        let mut scope = Self::Missing;
        for tag in tags {
            match tag {
                // IS_PASSWORD、IS_PRIVATE、数字密码和全部 PIN（含 PIN_SET）。
                31 | 61 | 63..=66 => return Self::Private,
                0..=68 if scope == Self::Missing => scope = Self::Normal,
                0..=68 => {}
                _ => scope = Self::Invalid,
            }
        }
        scope
    }

    pub fn privacy(self, field: Field) -> ProbePrivacy {
        match (self, field) {
            (Self::Private, _) | (_, Field::Password) => ProbePrivacy::Private,
            (_, Field::Unverified) => ProbePrivacy::Unknown,
            (Self::Normal, _) => ProbePrivacy::Normal,
            (Self::Missing, Field::PlainEdit) => ProbePrivacy::ContextOnly,
            _ => ProbePrivacy::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Field {
    Unverified,
    Other,
    PlainEdit,
    Password,
}

impl Field {
    pub fn edit(password_style: bool, masked: bool, style_known: bool, exact: bool) -> Self {
        if password_style || masked {
            Self::Password
        } else if !style_known {
            Self::Unverified
        } else if exact {
            Self::PlainEdit
        } else {
            Self::Other
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Keyboard {
    Enabled,
    Unknown,
    Disabled,
}

impl Keyboard {
    pub fn flags(disabled: Option<bool>, empty: Option<bool>) -> Self {
        match (disabled, empty) {
            (Some(true), _) | (_, Some(true)) => Self::Disabled,
            (Some(false), Some(false)) => Self::Enabled,
            _ => Self::Unknown,
        }
    }

    pub fn restrict(self, privacy: ProbePrivacy) -> ProbePrivacy {
        match self {
            Self::Disabled => ProbePrivacy::Private,
            Self::Unknown if !privacy.is_private() => ProbePrivacy::Unknown,
            _ => privacy,
        }
    }
}

pub(crate) fn left_limit(privacy: ProbePrivacy, caps: Caps) -> Option<usize> {
    if !caps.contains(Caps::BASIC_INPUT.union(Caps::CONTEXT_READ)) {
        return None;
    }
    privacy.left_limit()
}

/// 只有允许个人读写时才请求可供学习的范围证明。Server 还要复验配置和应用策略。
pub(crate) fn permits_proof(privacy: ProbePrivacy, caps: Caps) -> bool {
    privacy == ProbePrivacy::Normal
        && left_limit(privacy, caps).is_some()
        && caps.contains(Caps::PERSONAL_READ.union(Caps::PERSONAL_WRITE))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Focus {
    pub context: usize,
    pub hwnd: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ProbeId {
    pub focus: Focus,
    pub epoch: u64,
    pub connection: u64,
    pub revision: u64,
}

impl ProbeId {
    /// 外层 HRESULT、会话 HRESULT、同步回调结果和回调后的身份必须同时成立。
    pub fn finish<T>(self, current: Option<Self>, success: bool, result: Option<T>) -> Option<T> {
        if success && current == Some(self) {
            result
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_secret_dominates_normal_unknown_and_native_evidence() {
        for tag in [31, 61, 63, 64, 65, 66] {
            let privacy = Scope::classify([0, 999, tag, 57]).privacy(Field::PlainEdit);
            assert_eq!(privacy, ProbePrivacy::Private);
            assert!(!privacy.allows_composition());
            assert_eq!(left_limit(privacy, Caps::SERVER_INTERNAL), None);
            assert!(!permits_proof(privacy, Caps::SERVER_INTERNAL));
        }
        assert_eq!(
            Scope::Normal.privacy(Field::Password),
            ProbePrivacy::Private
        );
    }

    #[test]
    fn only_independently_verified_missing_scope_gets_a_short_prefix() {
        let missing = Scope::classify([]);
        assert_eq!(missing, Scope::Missing);
        assert_eq!(missing.privacy(Field::Other), ProbePrivacy::Unknown);
        let readonly = missing.privacy(Field::PlainEdit);
        assert_eq!(readonly, ProbePrivacy::ContextOnly);
        assert_eq!(left_limit(readonly, Caps::SERVER_INTERNAL), Some(16));
        assert!(!permits_proof(readonly, Caps::SERVER_INTERNAL));
        for invalid in [
            Scope::Invalid,
            Scope::classify([0, 69]),
            Scope::classify([-1, 57]),
        ] {
            let privacy = invalid.privacy(Field::PlainEdit);
            assert_eq!(privacy, ProbePrivacy::Unknown);
            assert_eq!(left_limit(privacy, Caps::SERVER_INTERNAL), None);
            assert!(!permits_proof(privacy, Caps::SERVER_INTERNAL));
        }
    }

    #[test]
    fn native_password_and_disabled_flags_override_uncertainty() {
        for scope in [
            Scope::Normal,
            Scope::Invalid,
            Scope::Missing,
            Scope::Private,
        ] {
            for field in [
                Field::edit(true, false, true, true),
                Field::edit(false, true, false, true),
            ] {
                let privacy = Keyboard::Unknown.restrict(scope.privacy(field));
                assert!(!privacy.allows_composition());
                assert_eq!(left_limit(privacy, Caps::SERVER_INTERNAL), None);
                assert!(!permits_proof(privacy, Caps::SERVER_INTERNAL));
            }
            for flags in [(None, Some(true)), (Some(true), None)] {
                assert!(
                    !Keyboard::flags(flags.0, flags.1)
                        .restrict(scope.privacy(Field::Other))
                        .allows_composition()
                );
            }
        }
        assert_eq!(
            Keyboard::Unknown.restrict(Scope::Private.privacy(Field::Unverified)),
            ProbePrivacy::Private
        );
    }

    #[test]
    fn unverified_fields_can_compose_but_never_collect() {
        let edit = Field::edit(false, false, true, true);
        assert_eq!(Scope::classify([]).privacy(edit).left_limit(), Some(16));
        for privacy in [
            Scope::Missing.privacy(Field::Other),
            Scope::classify([]).privacy(Field::edit(false, false, true, false)),
            Scope::Invalid.privacy(edit),
            Scope::Normal.privacy(Field::edit(false, false, false, true)),
            Keyboard::flags(None, Some(false)).restrict(ProbePrivacy::Normal),
        ] {
            assert_eq!(privacy, ProbePrivacy::Unknown);
            assert!(privacy.allows_composition());
            assert_eq!(left_limit(privacy, Caps::SERVER_INTERNAL), None);
            assert!(!permits_proof(privacy, Caps::SERVER_INTERNAL));
        }
    }

    #[test]
    fn session_read_and_personal_proof_are_separate() {
        let normal = Scope::classify([0, 57]).privacy(Field::Other);
        let basic = Caps::BASIC_INPUT;
        for denied in [Caps::NONE, basic, basic.union(Caps::PERSONAL_READ)] {
            assert_eq!(left_limit(normal, denied), None);
            assert_eq!(left_limit(ProbePrivacy::ContextOnly, denied), None);
        }
        let read = basic.union(Caps::CONTEXT_READ);
        assert_eq!(left_limit(normal, read), Some(128));
        assert!(!permits_proof(normal, read));
        assert!(!permits_proof(normal, read.union(Caps::PERSONAL_READ)));
        assert!(permits_proof(normal, Caps::SERVER_INTERNAL));
    }

    #[test]
    fn failed_sync_missing_callback_and_reentrant_changes_discard_results() {
        let focus = Focus {
            context: 1,
            hwnd: 2,
        };
        let id = ProbeId {
            focus,
            epoch: 3,
            connection: 4,
            revision: 5,
        };
        assert_eq!(id.finish(Some(id), true, Some("left")), Some("left"));
        assert_eq!(id.finish(Some(id), false, Some("left")), None);
        assert_eq!(id.finish::<&str>(Some(id), true, None), None);
        for current in [
            None,
            Some(ProbeId { epoch: 6, ..id }),
            Some(ProbeId {
                connection: 6,
                ..id
            }),
            Some(ProbeId { revision: 6, ..id }),
            Some(ProbeId {
                focus: Focus { hwnd: 6, ..focus },
                ..id
            }),
            Some(ProbeId {
                focus: Focus {
                    context: 6,
                    ..focus
                },
                ..id
            }),
        ] {
            assert_eq!(id.finish(current, true, Some("left")), None);
        }
    }
}
