//! 记忆事件的冻结身份与状态词汇。
//!
//! 规格 4.6 要求区分六类版本。本模块冻结其中与提交事务直接相关的四类:
//! [`CommitId`]、[`CompositionId`]、[`PublicationRevision`] 与
//! [`MemoryRevision`];`CandidateId + PoolRevision` 留在候选层,
//! `PrivacyGeneration` 暂时沿用 `u64`(见 [`crate::access`])。
//! 规格 4.3 的作用域词汇 [`ScopeId`] / [`MemoryScope`] 也在这里冻结。
//!
//! 身份一旦写下就不可伪造、不可复用:
//!
//! * [`CommitId`] 与 [`CompositionId`] 由随机启动实例 ID 加单调计数器组成,
//!   跨进程重启不会撞号;计数器只在 [`IdentitySource`] 内部推进。
//! * 修订号只表达「哪一份不可变视图」,不携带正文。
//!
//! 这里刻意不依赖任何序列化库:协议层(T04)以后按自己的 wire 格式转换,
//! 记忆层只保证类型与不变量。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 一次具体提交的长期身份。
///
/// `instance` 是进程启动时生成的随机实例 ID,`counter` 是该实例内单调递增的
/// 提交序号。排序按 `(instance, counter)`,同一实例内即提交顺序。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct CommitId {
    /// 随机启动实例 ID;0 保留给测试占位,不会由 [`IdentitySource::new`] 产生。
    pub instance: u64,
    /// 实例内单调计数器,从 1 开始。
    pub counter: u64,
}

impl CommitId {
    /// 尚未分配的占位身份;只用于测试或「没有提交」的显式表达。
    pub const UNASSIGNED: Self = Self {
        instance: 0,
        counter: 0,
    };

    /// 是否已由 [`IdentitySource`] 分配。
    pub const fn is_assigned(self) -> bool {
        self.instance != 0 && self.counter != 0
    }
}

impl std::fmt::Display for CommitId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:016x}-{}", self.instance, self.counter)
    }
}

/// 一轮完整组字及分段过程的身份。
///
/// 同一次组合里的多段提交共享一个 `CompositionId`,用序号区分先后;
/// 组合结束(回车、标点、整串落定)后不再复用。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct CompositionId {
    pub instance: u64,
    pub counter: u64,
}

impl CompositionId {
    pub const UNASSIGNED: Self = Self {
        instance: 0,
        counter: 0,
    };

    pub const fn is_assigned(self) -> bool {
        self.instance != 0 && self.counter != 0
    }
}

impl std::fmt::Display for CompositionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:016x}-{}", self.instance, self.counter)
    }
}

/// 本地随机生成、不可读的作用域标识。
///
/// 它只由本地随机状态产生,绝不能由窗口标题、文件路径、URL、聊天对象或
/// 正文摘要派生,也不进入任何可读的持久化字段。0 表示尚未分配(测试占位),
/// 正式作用域由后续持久化层分配非零值。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct ScopeId(pub u64);

impl ScopeId {
    /// 尚未分配的作用域标识;不会匹配任何正式分域。
    pub const UNASSIGNED: Self = Self(0);

    /// 是否已由本地随机源分配。
    pub const fn is_assigned(self) -> bool {
        self.0 != 0
    }
}

/// 一段个人记忆的归属范围。
///
/// 默认只有全局基础词汇;分域必须有显式授权,
/// 无可靠身份时退回授权允许的最小范围。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum MemoryScope {
    /// 普通全局词库,所有授权作用域共享。
    #[default]
    Global,
    /// 用户显式授权的应用、应用组或工作区。
    Domain(ScopeId),
    /// 当前输入会话的短期范围;不进入长期全局索引。
    Session(u64),
}

impl MemoryScope {
    /// 是否属于全局基础词汇。
    pub const fn is_global(self) -> bool {
        matches!(self, Self::Global)
    }

    /// 分域标识;`Global` 与 `Session` 返回 `None`。
    pub const fn domain_id(self) -> Option<ScopeId> {
        match self {
            Self::Domain(id) => Some(id),
            Self::Global | Self::Session(_) => None,
        }
    }
}

/// 用户实际看到的候选版本。只在发布那一刻有效,不跨版本引用候选。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct PublicationRevision(pub u64);

/// 一份不可变记忆索引的版本。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct MemoryRevision(pub u64);

impl MemoryRevision {
    pub const fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }
}

/// 提交为什么发生。证明的是用户意图,不是宿主写回成功。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum IntentProof {
    /// 用户明确点选/数字选了某个候选。
    ExplicitSelection,
    /// 回车确认原样输入。
    EnterConfirm,
    /// 标点、长度上限、失焦等引擎自动落定。
    AutoCommit,
    /// 分段连续上屏后自动合成的整句。
    PhraseBuild,
    /// 用户明确确认了英文/混合表达。
    EnglishConfirm,
}

impl IntentProof {
    /// 是否代表用户显式动作(而不是引擎自动落定)。
    pub const fn is_explicit(self) -> bool {
        matches!(
            self,
            Self::ExplicitSelection | Self::EnterConfirm | Self::EnglishConfirm
        )
    }
}

/// 宿主是否真的把文本写进了文档(或测试模拟的确认)。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum WriteProof {
    /// 宿主编辑会话/文本服务确认写回成功。
    HostAck,
    /// 立即兼容模式:没有宿主确认通道时,提交即按旧行为生效。
    ImmediateCompat,
    /// 测试或 Bench 的模拟宿主确认器。
    SimulatedHost,
}

/// 待确认提交被丢弃的原因。丢弃后永久不可再转为 [`CommitState::Applied`]。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum DiscardReason {
    /// 宿主写回失败。
    Failed,
    /// 用户取消、焦点丢失或组合被取消。
    Cancelled,
    /// 超过确认窗口。
    Expired,
    /// 隐私状态切换到 `Private` / `Unknown`,代次失效。
    PrivacyChanged,
    /// 同一写回被多个路径确认,无法判断哪一份真正生效。
    Ambiguous,
}

impl DiscardReason {
    /// 是否由隐私代次失效触发。
    pub const fn is_privacy(self) -> bool {
        matches!(self, Self::PrivacyChanged)
    }
}

/// 撤回一个已生效提交的原因。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum WithdrawCause {
    /// 上屏后立刻改选,原选择是误选。
    Mispick,
    /// 用户在同键下改选了别的目标。
    Reselection,
    /// 宿主报告只删掉了提交的一部分。
    PartialDelete,
    /// 宿主明确撤销(退格、Ctrl+Z、选区替换等已补证的撤销)。
    HostUndo,
    /// 隐私代次失效,已生效的个人贡献不得继续保留。
    PrivacyChanged,
}

impl WithdrawCause {
    /// 是否由隐私切换触发。
    pub const fn is_privacy(self) -> bool {
        matches!(self, Self::PrivacyChanged)
    }
}

/// 一次提交在事务账本中的状态。
///
/// ```text
/// Proposed → Applied → Provisional → Stable → Consolidated
///      └──── Discarded(任意失败/取消/过期/隐私/歧义)
///                       任意有效阶段 ────────→ Revoked
/// ```
///
/// `Discarded` 与 `Revoked` 是终态,之后绝不允许再转为 `Applied`。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum CommitState {
    /// 已登记,尚未得到宿主写回证明;学习增量不得执行。
    #[default]
    Proposed,
    /// 已确认写回;学习增量恰好执行一次。
    Applied,
    /// 已过即时撤回窗口,仍在可验证的稳定化过程中。
    Provisional,
    /// 已稳定,可以进入贡献账本。
    Stable,
    /// 已合并进长期索引。
    Consolidated,
    /// 未生效即被丢弃;学习增量永远不执行。
    Discarded,
    /// 已生效后被撤回;派生结果需要按贡献账本撤销。
    Revoked,
}

impl CommitState {
    /// `Discarded` / `Revoked` 是不可逆终态。
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Discarded | Self::Revoked)
    }

    /// 学习增量是否已经(或应当)执行过。
    pub const fn learning_applied(self) -> bool {
        matches!(
            self,
            Self::Applied | Self::Provisional | Self::Stable | Self::Consolidated
        )
    }

    /// 是否仍是等待宿主确认的提案。
    pub const fn is_proposed(self) -> bool {
        matches!(self, Self::Proposed)
    }
}

/// 进程内身份分配器:随机实例 ID + 两个独立单调计数器。
///
/// 实例 ID 由启动时刻、进程 ID 与进程内序号混合后过一遍 SplitMix64,
/// 不引入随机数依赖;测试可用 [`IdentitySource::with_instance`] 固定。
#[derive(Debug)]
pub struct IdentitySource {
    instance: u64,
    commits: u64,
    compositions: u64,
}

static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(0);

impl IdentitySource {
    /// 为当前进程生成一个随机实例 ID。
    pub fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos() as u64);
        let pid = u64::from(std::process::id());
        let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let mixed = splitmix64(nanos ^ pid.rotate_left(32) ^ splitmix64(seq));
        Self {
            instance: if mixed == 0 { 1 } else { mixed },
            commits: 0,
            compositions: 0,
        }
    }

    /// 固定实例 ID,供测试与重连回放构造确定身份。
    pub const fn with_instance(instance: u64) -> Self {
        Self {
            instance,
            commits: 0,
            compositions: 0,
        }
    }

    /// 当前实例 ID。
    pub const fn instance(&self) -> u64 {
        self.instance
    }

    /// 分配下一个提交身份。
    pub fn next_commit(&mut self) -> CommitId {
        self.commits = self.commits.saturating_add(1);
        CommitId {
            instance: self.instance,
            counter: self.commits,
        }
    }

    /// 分配下一轮组合身份。
    pub fn next_composition(&mut self) -> CompositionId {
        self.compositions = self.compositions.saturating_add(1);
        CompositionId {
            instance: self.instance,
            counter: self.compositions,
        }
    }
}

impl Default for IdentitySource {
    fn default() -> Self {
        Self::new()
    }
}

/// SplitMix64 的最后一步混合;只用于把启动熵摊匀,不作密码学用途。
const fn splitmix64(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = value;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_ids_are_monotonic_and_instances_do_not_collide() {
        let mut first = IdentitySource::with_instance(7);
        let mut second = IdentitySource::with_instance(8);
        let a = first.next_commit();
        let b = first.next_commit();
        let c = second.next_commit();
        assert!(a < b, "同一实例按分配顺序递增");
        assert_ne!(a.instance, c.instance, "不同启动实例不撞号");
        assert_eq!(a.counter, 1);
        assert_eq!(b.counter, 2);
        assert!(a.is_assigned() && b.is_assigned() && c.is_assigned());
        assert!(!CommitId::UNASSIGNED.is_assigned());
    }

    #[test]
    fn composition_ids_have_their_own_counter() {
        let mut ids = IdentitySource::with_instance(9);
        let commit = ids.next_commit();
        let first = ids.next_composition();
        let second = ids.next_composition();
        assert_eq!(commit.counter, 1);
        assert_eq!(first.counter, 1, "组合计数与提交计数互不干扰");
        assert_eq!(second.counter, 2);
        assert!(first.is_assigned() && second.is_assigned());
    }

    #[test]
    fn terminal_states_never_report_applied_learning() {
        for state in [CommitState::Discarded, CommitState::Revoked] {
            assert!(state.is_terminal());
            assert!(!state.learning_applied());
            assert!(!state.is_proposed());
        }
        for state in [
            CommitState::Applied,
            CommitState::Provisional,
            CommitState::Stable,
            CommitState::Consolidated,
        ] {
            assert!(state.learning_applied());
            assert!(!state.is_terminal());
        }
        assert!(CommitState::Proposed.is_proposed());
        assert!(!CommitState::Proposed.learning_applied());
    }

    #[test]
    fn intent_proof_distinguishes_explicit_user_actions() {
        assert!(IntentProof::ExplicitSelection.is_explicit());
        assert!(IntentProof::EnterConfirm.is_explicit());
        assert!(IntentProof::EnglishConfirm.is_explicit());
        assert!(!IntentProof::AutoCommit.is_explicit());
        assert!(!IntentProof::PhraseBuild.is_explicit());
    }

    #[test]
    fn revisions_only_move_forward() {
        assert_eq!(MemoryRevision(4).next(), MemoryRevision(5));
        assert!(PublicationRevision(2) < PublicationRevision(3));
    }

    #[test]
    fn scope_ids_are_opaque_and_never_global_by_accident() {
        let domain = MemoryScope::Domain(ScopeId(7));
        assert!(!domain.is_global());
        assert_eq!(domain.domain_id(), Some(ScopeId(7)));
        assert_eq!(MemoryScope::Global.domain_id(), None);
        assert_eq!(MemoryScope::Session(3).domain_id(), None);
        assert_eq!(MemoryScope::default(), MemoryScope::Global);
        assert!(!ScopeId::UNASSIGNED.is_assigned());
        assert!(ScopeId(7).is_assigned());
    }
}
