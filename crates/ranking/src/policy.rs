//! 发布位置、保护与学习行为。
//!
//! 蓝图 5.5 把原先混在 `Candidate.full`/`trusted`/`personal` 上的三类语义拆开:
//! 位置决定候选属于哪个展示槽,保护只表达用户意图,学习行为只表达什么时候
//! 写用户词库。三者都不隐式决定神经模型是否运行(模型资格见
//! [`crate::Eligibility`])。

/// 用户学习达到这个层级才硬锁首位。
///
/// 与现有产品行为一致(期望仍记得的使用次数达到两次),`lueying-core` 的
/// 学习层直接复用本常量,避免发布器与学习层各写一个阈值。
pub const PROMOTE_LEVEL: f64 = 1.0;

/// 候选在发布列表里的位置类别。
///
/// 保护顺序(蓝图 5.5):明确置顶 → 当前显式快捷触发 → 用户自定义精确短语 →
/// 正常排序候选 → 动作和其他附属入口。[`Placement::priority`] 是这条顺序的
/// 唯一编码。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum Placement {
    /// 正常竞争排序的候选。
    #[default]
    Competitive,
    /// 用户明确置顶。
    Pinned,
    /// 当前显式快捷触发(日期、时间、符号、邮箱、网址)。
    QuickPriority,
    /// 用户自定义精确短语。
    CustomPriority,
    /// 动作及其他附属入口:可以展示,但不参与普通候选竞争。
    ActionSlot,
}

impl Placement {
    /// 名次越小越优先;与蓝图 5.5 的保护顺序一致。
    pub fn priority(self) -> u8 {
        match self {
            Self::Pinned => 0,
            Self::QuickPriority => 1,
            Self::CustomPriority => 2,
            Self::Competitive => 3,
            Self::ActionSlot => 4,
        }
    }

    /// 是否属于用户显式保护的位置。
    pub fn is_protected(self) -> bool {
        matches!(
            self,
            Self::Pinned | Self::QuickPriority | Self::CustomPriority
        )
    }
}

/// 用户意图相关的保护位。只影响首位提升,不影响候选是否存在。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Protection {
    /// 只禁用学习首位锁,不移除普通学习加分(旧 `suppress_promotion`)。
    pub suppress_promotion: bool,
    /// 句首有可用的非语气词时,仅依附前文的语气词不自动升首
    /// (旧 `needs_clause_prefix`)。
    pub needs_clause_prefix: bool,
}

/// 候选上屏后写入哪个学习空间。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum LearnPolicy {
    /// 中文词与整句:按读音键学习。
    #[default]
    Chinese,
    /// 英文词:只按用户明确确认学习。
    EnglishExplicit,
    /// 中英文混合路径:只按用户明确确认学习。
    MixedExplicit,
    /// 不学习(表情、动作、形码、原样上屏等)。
    None,
}

impl LearnPolicy {
    /// 是否写用户词库。
    pub fn learns(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// 学习行为:学习键、规范字形与旧实现的补全/纠正标记。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Learning {
    pub policy: LearnPolicy,
    /// 学习键(规范化读音串)。纠正与补全候选用纠正后的键。
    pub key: Option<String>,
    /// 学习用的规范字形;简繁转换显示文本时与 `Candidate.text` 不同。
    pub canonical_text: Option<String>,
    /// 用户词库在该键下学过这个词。
    pub learned: bool,
    /// 手误纠正产生:界面标灰字,学习按纠正后的键。
    pub correction: bool,
    /// 末音节补全/联想候选:吃掉整串输入,学习键是补全后的音节串。
    pub completion: bool,
}

impl Learning {
    /// 是否禁止学习。`no_learn` 只影响学习,不影响展示与排序。
    pub fn suppresses_learning(&self) -> bool {
        !self.policy.learns()
    }
}
