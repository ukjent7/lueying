//! 统一权限与隐私策略。
//!
//! 有效权限是所有约束的交集:用户总配置、应用配置、输入范围隐私状态、
//! 当前焦点、作用域授权与功能开关。`Unknown` 与 `Private` 一律 fail-closed,
//! 不因为某个上层开关打开就放行采集或读取个人记忆。
//!
//! 应用禁学是单调收紧:应用配置只能比用户总配置更严格,后续普通上下文
//! 回报不能把它覆盖回可学习状态。

/// 输入范围的隐私状态。`Unknown` 表示探测失败或结果不可信,按私密处理。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum PrivacyState {
    /// 未探测、读取失败或探测过程 panic;不得读取/采集宿主正文。
    #[default]
    Unknown,
    /// 普通输入范围;仍需与其余约束取交集。
    Normal,
    /// 密码、无痕或显式私密范围;不得读取/采集/持久化任何正文。
    Private,
}

impl PrivacyState {
    /// `Unknown` 与 `Private` 都禁止宿主正文与个人记忆。
    pub const fn is_restricted(self) -> bool {
        matches!(self, Self::Unknown | Self::Private)
    }
}

/// 学习强度。应用配置只能收紧用户总配置,不能放宽。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum LearningMode {
    /// 完全禁学:不写用户词库、词序或长期记忆。
    #[default]
    Disabled,
    /// 只在当前会话内学习,不落盘。
    SessionOnly,
    /// 按授权持久化学习结果。
    Persistent,
}

impl LearningMode {
    /// 两个配置取更严格的一档。
    pub const fn tighter(self, other: Self) -> Self {
        if self as u8 <= other as u8 {
            self
        } else {
            other
        }
    }

    /// 是否允许任何形式的学习写入。
    pub const fn records(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    /// 是否允许把学习结果持久化。
    pub const fn persists(self) -> bool {
        matches!(self, Self::Persistent)
    }
}

/// 计算一次 `MemoryAccess` 所需的全部输入。
///
/// `last_privacy` 与 `privacy_generation` 来自上一次求值结果:状态切到
/// `Private` 或 `Unknown` 时由 [`MemoryAccess::evaluate`] 递增代次。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryPolicyInput {
    /// 用户总配置。
    pub user_learning: LearningMode,
    /// 应用级配置;`None` 表示没有应用覆盖。
    pub app_learning: Option<LearningMode>,
    /// 本次输入范围的隐私状态。
    pub privacy: PrivacyState,
    /// 上一次求值时的隐私状态,用于递增 `privacy_generation`。
    pub last_privacy: PrivacyState,
    /// 当前焦点是否在本输入框。
    pub focused: bool,
    /// 当前应用/窗口是否获得作用域授权。
    pub scope_authorized: bool,
    /// 是否允许读取宿主正文(功能开关)。
    pub host_read_enabled: bool,
    /// 是否允许捕获输入(功能开关)。
    pub capture_enabled: bool,
    /// 是否允许读取并展示个人记忆(功能开关)。
    pub expose_enabled: bool,
    /// 是否允许使用神经短期记忆。
    pub neural_memory_enabled: bool,
    /// 是否允许记录评测事实。
    pub evaluation_enabled: bool,
    /// 上一次求值得到的代次。
    pub privacy_generation: u64,
}

impl Default for MemoryPolicyInput {
    fn default() -> Self {
        Self {
            user_learning: LearningMode::Disabled,
            app_learning: None,
            privacy: PrivacyState::Unknown,
            last_privacy: PrivacyState::Unknown,
            focused: false,
            scope_authorized: false,
            host_read_enabled: false,
            capture_enabled: false,
            expose_enabled: false,
            neural_memory_enabled: false,
            evaluation_enabled: false,
            privacy_generation: 0,
        }
    }
}

impl MemoryPolicyInput {
    /// 显式构造「普通范围 + 全部授权打开」的基线;调用方仍可逐项收紧。
    pub const fn normal() -> Self {
        Self {
            user_learning: LearningMode::Persistent,
            app_learning: None,
            privacy: PrivacyState::Normal,
            last_privacy: PrivacyState::Normal,
            focused: true,
            scope_authorized: true,
            host_read_enabled: true,
            capture_enabled: true,
            expose_enabled: true,
            neural_memory_enabled: true,
            evaluation_enabled: true,
            privacy_generation: 0,
        }
    }
}

/// 一次求值后的有效权限。所有字段都已与全部约束取过交集。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryAccess {
    pub can_read_host: bool,
    pub can_capture: bool,
    pub can_expose: bool,
    pub can_persist: bool,
    pub can_use_neural_memory: bool,
    pub can_record_evaluation: bool,
    pub privacy_generation: u64,
    pub privacy: PrivacyState,
    /// 收紧后的有效学习强度;私密/未知状态下为 `Disabled`。
    pub learning: LearningMode,
}

impl MemoryAccess {
    /// 所有权限关闭;`Unknown` 与 `Private` 走这条路径。
    pub const fn denied(privacy: PrivacyState, privacy_generation: u64) -> Self {
        Self {
            can_read_host: false,
            can_capture: false,
            can_expose: false,
            can_persist: false,
            can_use_neural_memory: false,
            can_record_evaluation: false,
            privacy_generation,
            privacy,
            learning: LearningMode::Disabled,
        }
    }

    /// 普通范围、全部授权打开的基线权限;引擎默认构造使用。
    pub const fn normal() -> Self {
        Self {
            can_read_host: true,
            can_capture: true,
            can_expose: true,
            can_persist: true,
            can_use_neural_memory: true,
            can_record_evaluation: true,
            privacy_generation: 0,
            privacy: PrivacyState::Normal,
            learning: LearningMode::Persistent,
        }
    }

    /// 统一交集求值入口。
    ///
    /// 先做 fail-closed 判断:隐私状态为 `Unknown` / `Private` 时,所有能力
    /// 直接关闭,不读取任何功能开关。普通范围下再逐项取交集,应用配置只能
    /// 收紧用户配置。
    pub fn evaluate(input: &MemoryPolicyInput) -> Self {
        let privacy_generation =
            if input.privacy.is_restricted() && input.privacy != input.last_privacy {
                input.privacy_generation.wrapping_add(1)
            } else {
                input.privacy_generation
            };
        if input.privacy.is_restricted() {
            return Self::denied(input.privacy, privacy_generation);
        }

        let app = input.app_learning.unwrap_or(LearningMode::Persistent);
        let learning = input.user_learning.tighter(app);
        let interactive = input.focused && input.scope_authorized;
        let can_capture = input.capture_enabled && interactive && learning.records();
        Self {
            // 读取宿主正文由独立开关控制;禁学只关闭写入,不改变读文配置。
            can_read_host: input.host_read_enabled && input.focused,
            can_capture,
            // 读取旧个人记忆与「是否继续学习」分开配置;禁学不必然清空旧词库。
            can_expose: input.expose_enabled && interactive,
            // 会话学习允许写入会话内存,但不允许落盘。
            can_persist: can_capture && learning.persists(),
            can_use_neural_memory: input.neural_memory_enabled && interactive && learning.records(),
            // 评测事实同样来自捕获的输入;捕获关闭时不记录。
            can_record_evaluation: input.evaluation_enabled && can_capture,
            privacy_generation,
            privacy: input.privacy,
            learning,
        }
    }

    /// 是否处于禁止读取/采集宿主正文的状态。
    pub const fn is_restricted(&self) -> bool {
        self.privacy.is_restricted()
    }

    /// 是否允许继续学习(会话或持久化;不要求落盘)。
    pub const fn can_learn(&self) -> bool {
        self.can_capture && self.learning.records()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_normal() -> MemoryPolicyInput {
        MemoryPolicyInput::normal()
    }

    #[test]
    fn unknown_and_private_deny_everything_even_with_all_switches_open() {
        for privacy in [PrivacyState::Unknown, PrivacyState::Private] {
            let input = MemoryPolicyInput {
                privacy,
                ..open_normal()
            };
            let access = MemoryAccess::evaluate(&input);
            assert!(!access.can_read_host, "{privacy:?} 读宿主");
            assert!(!access.can_capture, "{privacy:?} 捕获");
            assert!(!access.can_expose, "{privacy:?} 读个人记忆");
            assert!(!access.can_persist, "{privacy:?} 持久化");
            assert!(!access.can_use_neural_memory, "{privacy:?} 神经记忆");
            assert!(!access.can_record_evaluation, "{privacy:?} 评测");
            assert_eq!(access.learning, LearningMode::Disabled);
        }
    }

    #[test]
    fn normal_persistent_opens_all_authorized_capabilities() {
        let access = MemoryAccess::evaluate(&open_normal());
        assert!(access.can_read_host);
        assert!(access.can_capture);
        assert!(access.can_expose);
        assert!(access.can_persist);
        assert!(access.can_use_neural_memory);
        assert!(access.can_record_evaluation);
        assert_eq!(access.learning, LearningMode::Persistent);
    }

    #[test]
    fn session_only_learns_but_never_persists() {
        let input = MemoryPolicyInput {
            user_learning: LearningMode::SessionOnly,
            ..open_normal()
        };
        let access = MemoryAccess::evaluate(&input);
        assert!(access.can_read_host);
        assert!(access.can_capture);
        assert!(access.can_expose);
        assert!(!access.can_persist);
        assert!(access.can_use_neural_memory);
        assert_eq!(access.learning, LearningMode::SessionOnly);
    }

    #[test]
    fn disabling_learning_stops_capture_and_persistence_but_keeps_host_read_config() {
        let input = MemoryPolicyInput {
            user_learning: LearningMode::Disabled,
            ..open_normal()
        };
        let access = MemoryAccess::evaluate(&input);
        assert!(access.can_read_host, "禁学仍可按配置读取宿主");
        assert!(!access.can_capture);
        assert!(access.can_expose, "旧个人记忆读取是独立配置");
        assert!(!access.can_persist);
        assert!(!access.can_use_neural_memory);
        assert!(!access.can_record_evaluation);
        assert_eq!(access.learning, LearningMode::Disabled);
    }

    #[test]
    fn app_disabled_learning_cannot_be_widened_by_user_or_later_input() {
        let input = MemoryPolicyInput {
            user_learning: LearningMode::Persistent,
            app_learning: Some(LearningMode::Disabled),
            ..open_normal()
        };
        let access = MemoryAccess::evaluate(&input);
        assert_eq!(access.learning, LearningMode::Disabled);
        assert!(!access.can_capture);
        assert!(!access.can_persist);

        // 后续普通 Context 只改变隐私状态,不改变应用配置。
        let later = MemoryPolicyInput {
            privacy: PrivacyState::Normal,
            last_privacy: PrivacyState::Private,
            privacy_generation: 1,
            ..input
        };
        let access = MemoryAccess::evaluate(&later);
        assert_eq!(access.learning, LearningMode::Disabled);
        assert!(!access.can_capture, "普通 Context 不得覆盖应用禁学");
        assert!(!access.can_persist);
    }

    #[test]
    fn user_disabled_learning_cannot_be_widened_by_app() {
        let input = MemoryPolicyInput {
            user_learning: LearningMode::Disabled,
            app_learning: Some(LearningMode::Persistent),
            ..open_normal()
        };
        let access = MemoryAccess::evaluate(&input);
        assert_eq!(access.learning, LearningMode::Disabled);
        assert!(!access.can_capture);
    }

    #[test]
    fn focus_scope_and_feature_switches_all_intersect() {
        let unfocused = MemoryPolicyInput {
            focused: false,
            ..open_normal()
        };
        let access = MemoryAccess::evaluate(&unfocused);
        assert!(!access.can_read_host);
        assert!(!access.can_capture);
        assert!(!access.can_expose);
        assert!(!access.can_use_neural_memory);
        assert!(!access.can_record_evaluation);

        let unscoped = MemoryPolicyInput {
            scope_authorized: false,
            ..open_normal()
        };
        let access = MemoryAccess::evaluate(&unscoped);
        assert!(access.can_read_host, "读宿主不受个人记忆作用域影响");
        assert!(!access.can_capture);
        assert!(!access.can_expose);
        assert!(!access.can_persist);

        let no_capture = MemoryPolicyInput {
            capture_enabled: false,
            ..open_normal()
        };
        let access = MemoryAccess::evaluate(&no_capture);
        assert!(!access.can_capture);
        assert!(!access.can_persist);
        assert!(!access.can_record_evaluation);
        assert!(access.can_expose);
    }

    #[test]
    fn privacy_generation_increments_only_when_restricted_state_changes() {
        let mut input = MemoryPolicyInput {
            privacy: PrivacyState::Private,
            last_privacy: PrivacyState::Normal,
            privacy_generation: 0,
            ..open_normal()
        };
        assert_eq!(MemoryAccess::evaluate(&input).privacy_generation, 1);

        // Private -> Private 不重复递增。
        input.last_privacy = PrivacyState::Private;
        input.privacy_generation = 1;
        assert_eq!(MemoryAccess::evaluate(&input).privacy_generation, 1);

        // Private -> Unknown 也是切到受限状态,递增。
        input.privacy = PrivacyState::Unknown;
        assert_eq!(MemoryAccess::evaluate(&input).privacy_generation, 2);

        // 回到普通状态不递增,但代次保留,旧任务仍可据此作废。
        input.last_privacy = PrivacyState::Unknown;
        input.privacy = PrivacyState::Normal;
        input.privacy_generation = 2;
        let access = MemoryAccess::evaluate(&input);
        assert_eq!(access.privacy_generation, 2);
        assert!(access.can_capture);
    }
}
