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

/// 发布追踪里的精确拒因/折叠原因。
///
/// 这是**诊断词汇**,不参与发布决策:发布器照旧按预算与去重规则决定谁上屏,
/// 本枚举只负责给每条被隐藏或折叠的候选一个明确、稳定、可对齐的原因。每个
/// 原因都映射到 [`crate::trace::LossReason`],折叠原因复用 `LowerUtility`,
/// 因为它们仍在发布名单里,只是让出了精选首段。
///
/// 与 [`crate::publish::PublishTraceRecord`] 一一对应:隐藏记录带
/// [`Self::loss_reason`],折叠记录带 [`Self::is_fold`] 为真的原因。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum PublishRefusal {
    /// 竞争性组合整句超出 `max_compositions`。
    CompositionBudget,
    /// 同一近似家族超出 `max_family`。
    FamilyBudget,
    /// 同一文字的更低优先级变体(不同切分)不重复占位。
    DuplicateText,
    /// 英文静态补全超出 `max_english_static` 或首屏预算。
    EnglishStaticBudget,
    /// 装饰(表情)的基座没有进入发布名单。
    DecorationBaseMissing,
    /// 超出 `max_published` 的名单截断。
    MaxPublishedTruncated,
    /// 组合整句带质量缺陷,被折叠到阶梯尾段(仍可选中)。
    FoldedBelowStaircase,
}

impl PublishRefusal {
    /// 稳定的诊断标签,不含任何用户文本。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CompositionBudget => "composition_budget",
            Self::FamilyBudget => "family_budget",
            Self::DuplicateText => "duplicate_text",
            Self::EnglishStaticBudget => "english_static_budget",
            Self::DecorationBaseMissing => "decoration_base_missing",
            Self::MaxPublishedTruncated => "max_published_truncated",
            Self::FoldedBelowStaircase => "folded_below_staircase",
        }
    }

    /// 写进 `Publication::hidden_reasons` 的丢因。折叠原因仍按 `LowerUtility` 归档,
    /// 与隐藏名单之外的既有语义保持一致。
    pub fn loss_reason(self) -> crate::trace::LossReason {
        use crate::trace::LossReason;
        match self {
            Self::CompositionBudget => LossReason::CompositionBudget,
            Self::FamilyBudget => LossReason::FamilyBudget,
            Self::EnglishStaticBudget => LossReason::EnglishPrefixBudget,
            Self::DuplicateText
            | Self::DecorationBaseMissing
            | Self::MaxPublishedTruncated
            | Self::FoldedBelowStaircase => LossReason::LowerUtility,
        }
    }

    /// 是否只是折叠(仍在发布名单里),而不是被隐藏。
    pub fn is_fold(self) -> bool {
        matches!(self, Self::FoldedBelowStaircase)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::LossReason;

    /// 每个拒因都有唯一标签;标签是报告与消融对齐的唯一键。
    #[test]
    fn refusal_labels_are_unique_and_stable() {
        let all = [
            PublishRefusal::CompositionBudget,
            PublishRefusal::FamilyBudget,
            PublishRefusal::DuplicateText,
            PublishRefusal::EnglishStaticBudget,
            PublishRefusal::DecorationBaseMissing,
            PublishRefusal::MaxPublishedTruncated,
            PublishRefusal::FoldedBelowStaircase,
        ];
        let mut labels: Vec<&'static str> = all.iter().map(|refusal| refusal.as_str()).collect();
        labels.sort_unstable();
        let unique = labels.len();
        labels.dedup();
        assert_eq!(labels.len(), unique, "拒因标签必须唯一: {labels:?}");
        assert_eq!(
            PublishRefusal::CompositionBudget.as_str(),
            "composition_budget"
        );
        assert_eq!(PublishRefusal::FamilyBudget.as_str(), "family_budget");
    }

    /// 隐藏原因与既有丢因一一对齐;折叠原因不冒充新的丢因。
    #[test]
    fn refusals_map_onto_existing_loss_reasons() {
        assert_eq!(
            PublishRefusal::CompositionBudget.loss_reason(),
            LossReason::CompositionBudget
        );
        assert_eq!(
            PublishRefusal::FamilyBudget.loss_reason(),
            LossReason::FamilyBudget
        );
        assert_eq!(
            PublishRefusal::EnglishStaticBudget.loss_reason(),
            LossReason::EnglishPrefixBudget
        );
        for refusal in [
            PublishRefusal::DuplicateText,
            PublishRefusal::DecorationBaseMissing,
            PublishRefusal::MaxPublishedTruncated,
            PublishRefusal::FoldedBelowStaircase,
        ] {
            assert_eq!(refusal.loss_reason(), LossReason::LowerUtility);
        }
        assert!(!PublishRefusal::CompositionBudget.is_fold());
        assert!(PublishRefusal::FoldedBelowStaircase.is_fold());
    }
}

/// 热 AR 的帧内负载。只使用准入计划，不需要候选文本或评分结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarmTier {
    pub trie_nodes: usize,
    pub candidates: usize,
}

impl WarmTier {
    /// 用候选数近似末端节点数。末端不必继续展开，按较低单价估算。
    pub fn estimated_us(self) -> u64 {
        let internal = self.trie_nodes.saturating_sub(self.candidates);
        400u64
            .saturating_add((internal as u64).saturating_mul(300))
            .saturating_add((self.candidates as u64).saturating_mul(100))
    }
}

/// 按 32、20、12 顺序返回首个预计能装进评分窗口的下标。
/// 全部超窗时仍给最小非空档一次机会（热缓存可能命中），绝不重试。
/// 空窗口或无候选时直接回基。调用方仍须检查实际截止时间。
pub fn predict_warm_tier(plans: &[WarmTier; 3], window_us: u64) -> Option<usize> {
    if window_us == 0 {
        return None;
    }
    let mut smallest = None;
    for (index, plan) in plans.iter().enumerate() {
        if plan.candidates == 0 {
            continue;
        }
        smallest = Some(index);
        if plan.estimated_us() <= window_us {
            break;
        }
    }
    smallest
}

#[cfg(test)]
mod tier_tests {
    use super::*;

    const PLANS: [WarmTier; 3] = [
        WarmTier {
            trie_nodes: 54,
            candidates: 32,
        },
        WarmTier {
            trie_nodes: 45,
            candidates: 20,
        },
        WarmTier {
            trie_nodes: 30,
            candidates: 12,
        },
    ];

    #[test]
    fn exact_window_and_priority() {
        assert_eq!(PLANS.map(WarmTier::estimated_us), [10200, 9900, 7000]);
        for (window, expected) in [
            (10200, 0),
            (10199, 1),
            (10000, 1),
            (9900, 1),
            (9899, 2),
            (7000, 2),
            (1, 2),
        ] {
            assert_eq!(predict_warm_tier(&PLANS, window), Some(expected));
        }
        assert_eq!(predict_warm_tier(&PLANS, 0), None);
    }

    #[test]
    fn empty_plans_and_best_effort() {
        let empty = WarmTier {
            trie_nodes: 0,
            candidates: 0,
        };
        assert_eq!(predict_warm_tier(&[empty; 3], 10000), None);
        let sparse = [empty, PLANS[1], empty];
        assert_eq!(predict_warm_tier(&sparse, 10000), Some(1));
        assert_eq!(predict_warm_tier(&sparse, 5000), Some(1));
    }

    #[test]
    fn independent_plans_need_not_have_monotone_costs() {
        let plans = [PLANS[2], PLANS[0], PLANS[1]];
        assert_eq!(predict_warm_tier(&plans, 10000), Some(0));
        assert_eq!(predict_warm_tier(&[PLANS[2]; 3], 7000), Some(0));
    }

    #[test]
    fn extreme_counts_do_not_wrap() {
        let huge = WarmTier {
            trie_nodes: usize::MAX,
            candidates: 1,
        };
        assert!(huge.estimated_us() > 10000);
        assert_eq!(
            WarmTier {
                trie_nodes: 1,
                candidates: 2
            }
            .estimated_us(),
            600
        );
        assert_eq!(
            predict_warm_tier(&[huge, PLANS[1], PLANS[2]], 10000),
            Some(1)
        );
    }
}
