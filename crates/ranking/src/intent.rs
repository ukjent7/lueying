//! 输入语言意图的第一版确定性判定。
//!
//! 蓝图 11.2 的完整意图模型需要训练数据(Phase 6)。本模块先固定 11.3 的
//! 确定性安全约束所需的那部分证据:中文可靠整词、完整拼音、纠错读法、英文
//! 整词/前缀与连续英文环境。判定结果只决定发布器如何安排英文候选的首屏与
//! 梯队,不改变中文候选自身的召回与排序。
//!
//! 规则与蓝图 11.3 的表格一一对应:
//!
//! | 输入条件 | 判定 |
//! |---|---|
//! | 连续英文环境且召回英文 | 英文 |
//! | 存在可信中文整词 | 中文 |
//! | 存在可信中文纠错读法 | 中文 |
//! | 存在真正中英混合跨度(且无可信中文整词) | 混合 |
//! | 完整拼音且召回英文(词典可能降级) | 混合 |
//! | 存在中文读法但并非完整拼音 | 中文 |
//! | 其他(品牌、技术词、纯英文输入) | 未知,英文正常竞争 |

/// 发布器使用的语言意图分类。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum InputIntent {
    /// 可信中文整词/纠错路径占优,英文静态前缀不进入首屏。
    Chinese,
    /// 明确连续英文环境,英文整词与高置信补全可以竞争首屏。
    English,
    /// 完整拼音成立但缺少可信中文整词(词典降级等),首屏最多一条英文静态前缀。
    Mixed,
    /// 没有可信中文证据,英文正常竞争。
    #[default]
    Unknown,
}

/// 判定意图所需的输入证据。字段只描述输入与召回事实,不包含候选位置。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IntentEvidence {
    /// 整串能按完整拼音读完。
    pub complete_pinyin: bool,
    /// 存在可信中文整词(覆盖整个输入、精确读法、词典命中)。
    pub trusted_chinese_whole: bool,
    /// 存在可信的中文手误纠正读法(整串、词典有词频)。
    pub chinese_correction: bool,
    /// 存在任何字面中文读法(整词或前缀)。
    pub chinese_hit: bool,
    /// 召回英文整词。
    pub english_exact: bool,
    /// 召回英文前缀补全。
    pub english_prefix: bool,
    /// 召回真正的中英混合跨度(同一候选同时含中文词段与英文跨度)。
    pub mixed_span: bool,
    /// 光标左侧当前分句是连续英文。
    pub latin_clause: bool,
    /// 词典资产处于降级状态;Phase 2 还没有运行时来源,保留字段给资产层。
    pub dictionary_degraded: bool,
}

impl IntentEvidence {
    /// 是否有任何英文召回。
    pub fn english(&self) -> bool {
        self.english_exact || self.english_prefix
    }
}

/// 触发判定的那条规则。只做诊断归类,不改变判定本身。
///
/// 首损归因与混输消融需要知道「为什么会判成这个意图」,而不是只看结果:
/// 同一条 `Mixed` 可能来自真正的中英混合跨度,也可能来自「完整拼音 + 英文召回」
/// 的降级路径,消融时两者的含义完全不同。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum IntentRule {
    /// 光标左侧是连续英文分句且有英文召回。
    LatinClause,
    /// 存在可信中文整词。
    TrustedChineseWhole,
    /// 存在可信的中文手误纠正读法。
    ChineseCorrection,
    /// 召回真正的中英混合跨度(且没有可信中文整词/纠错)。
    MixedSpan,
    /// 有中文读法且整串能按完整拼音读完。
    ChineseHitCompletePinyin,
    /// 完整拼音成立并召回英文,但缺少可信中文整词。
    EnglishWithCompletePinyin,
    /// 词典资产降级且完整拼音成立。
    DegradedDictionary,
    /// 没有可信证据:英文正常竞争。
    Unknown,
}

impl IntentRule {
    /// 该规则判定的意图。与 [`resolve`] 的映射逐一对应。
    pub fn intent(self) -> InputIntent {
        match self {
            Self::LatinClause => InputIntent::English,
            Self::TrustedChineseWhole
            | Self::ChineseCorrection
            | Self::ChineseHitCompletePinyin => InputIntent::Chinese,
            Self::MixedSpan | Self::EnglishWithCompletePinyin | Self::DegradedDictionary => {
                InputIntent::Mixed
            }
            Self::Unknown => InputIntent::Unknown,
        }
    }

    /// 稳定的诊断标签,不含任何用户文本。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LatinClause => "latin_clause",
            Self::TrustedChineseWhole => "trusted_chinese_whole",
            Self::ChineseCorrection => "chinese_correction",
            Self::MixedSpan => "mixed_span",
            Self::ChineseHitCompletePinyin => "chinese_hit_complete_pinyin",
            Self::EnglishWithCompletePinyin => "english_with_complete_pinyin",
            Self::DegradedDictionary => "degraded_dictionary",
            Self::Unknown => "unknown",
        }
    }
}

/// 一条意图判定结果:意图 + 触发它的规则。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntentDecision {
    /// 判定出的意图,与 [`resolve`] 逐位一致。
    pub intent: InputIntent,
    /// 触发这条判定的规则。
    pub rule: IntentRule,
}

impl IntentDecision {
    /// 是否由混合证据触发(真正混合跨度或完整拼音降级)。
    pub fn is_mixed_path(&self) -> bool {
        self.rule == IntentRule::MixedSpan
            || self.rule == IntentRule::EnglishWithCompletePinyin
            || self.rule == IntentRule::DegradedDictionary
    }
}

/// 按 11.3 的确定性表判定意图,并给出触发的规则。
///
/// 只读诊断:规则顺序与 [`resolve`] 完全一致,不会改变任何判定。
pub fn resolve_traced(evidence: &IntentEvidence) -> IntentDecision {
    let rule = rule_of(evidence);
    IntentDecision {
        intent: rule.intent(),
        rule,
    }
}

/// 命中的规则。分支顺序就是 11.3 的优先级顺序。
pub fn rule_of(evidence: &IntentEvidence) -> IntentRule {
    if evidence.latin_clause && evidence.english() {
        return IntentRule::LatinClause;
    }
    if evidence.trusted_chinese_whole {
        return IntentRule::TrustedChineseWhole;
    }
    if evidence.chinese_correction {
        return IntentRule::ChineseCorrection;
    }
    // 真正的混合跨度是强证据:中文可靠整词/纠错仍优先,但没有可信中文
    // 整词时,混合路径应当正常竞争,而不是被「完整拼音」一概判成中文。
    if evidence.mixed_span {
        return IntentRule::MixedSpan;
    }
    if evidence.chinese_hit && evidence.complete_pinyin {
        return IntentRule::ChineseHitCompletePinyin;
    }
    if evidence.english() && evidence.complete_pinyin {
        return IntentRule::EnglishWithCompletePinyin;
    }
    if evidence.dictionary_degraded && evidence.complete_pinyin {
        return IntentRule::DegradedDictionary;
    }
    IntentRule::Unknown
}

/// 按 11.3 的确定性表判定输入意图。
pub fn resolve(evidence: &IntentEvidence) -> InputIntent {
    rule_of(evidence).intent()
}

/// 光标左侧当前分句是否是连续英文。
///
/// 判断 `I went` 与 `用 GitHub 写...` 的区别:必须有词边界,并且当前分句
/// 只由字母、空格与撇号组成。中文、标点或换行都结束英文分句。
pub fn continues_latin_clause(context: &str) -> bool {
    if !context.ends_with(' ') {
        return false;
    }
    let clause = context
        .rsplit(['。', '！', '？', '；', '\n', '\r', '!', '?', ';'])
        .next()
        .unwrap_or_default();
    let clause = clause.rsplit_once(". ").map_or(clause, |(_, tail)| tail);
    clause.bytes().any(|b| b.is_ascii_alphabetic())
        && clause
            .bytes()
            .all(|b| b.is_ascii_alphabetic() || matches!(b, b' ' | b'\''))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence() -> IntentEvidence {
        IntentEvidence::default()
    }

    #[test]
    fn backed_chinese_whole_word_wins_without_english_context() {
        let mut e = evidence();
        e.trusted_chinese_whole = true;
        e.complete_pinyin = true;
        e.english_prefix = true;
        assert_eq!(resolve(&e), InputIntent::Chinese);
    }

    #[test]
    fn explicit_latin_clause_lets_english_compete() {
        let mut e = evidence();
        e.trusted_chinese_whole = true;
        e.english_prefix = true;
        e.latin_clause = true;
        assert_eq!(resolve(&e), InputIntent::English);
    }

    #[test]
    fn complete_pinyin_without_chinese_whole_is_mixed() {
        let mut e = evidence();
        e.complete_pinyin = true;
        e.english_prefix = true;
        assert_eq!(resolve(&e), InputIntent::Mixed);
    }

    #[test]
    fn brand_and_technical_input_is_unknown() {
        let mut e = evidence();
        e.english_prefix = true;
        assert_eq!(resolve(&e), InputIntent::Unknown);
    }

    #[test]
    fn true_mixed_span_is_mixed_without_chinese_whole() {
        let mut e = evidence();
        e.english_exact = true;
        e.mixed_span = true;
        assert_eq!(resolve(&e), InputIntent::Mixed);
        // 完整拼音 + 中文命中也不能吞掉真正的混合跨度;只有可信中文整词
        // 或纠错读法优先。
        e.complete_pinyin = true;
        e.chinese_hit = true;
        assert_eq!(resolve(&e), InputIntent::Mixed);
        // 可信中文整词仍优先于混合路径。
        e.trusted_chinese_whole = true;
        assert_eq!(resolve(&e), InputIntent::Chinese);
        // 连续英文分句也仍优先于混合跨度。
        e.trusted_chinese_whole = false;
        e.latin_clause = true;
        assert_eq!(resolve(&e), InputIntent::English);
    }

    /// 原始 11.3 判定阶梯的独立副本,用于逐例核对重构后的判定。
    fn reference_resolve(evidence: &IntentEvidence) -> InputIntent {
        if evidence.latin_clause && evidence.english() {
            return InputIntent::English;
        }
        if evidence.trusted_chinese_whole || evidence.chinese_correction {
            return InputIntent::Chinese;
        }
        if evidence.mixed_span {
            return InputIntent::Mixed;
        }
        if evidence.chinese_hit && evidence.complete_pinyin {
            return InputIntent::Chinese;
        }
        if evidence.english() && evidence.complete_pinyin {
            return InputIntent::Mixed;
        }
        if evidence.dictionary_degraded && evidence.complete_pinyin {
            return InputIntent::Mixed;
        }
        InputIntent::Unknown
    }

    /// 九个证据位全部组合:重构后的判定必须与原始阶梯逐例一致。
    #[test]
    fn resolve_matches_the_original_ladder_on_every_evidence_combination() {
        for mask in 0u32..(1 << 9) {
            let evidence = IntentEvidence {
                complete_pinyin: mask & 1 != 0,
                trusted_chinese_whole: mask & 2 != 0,
                chinese_correction: mask & 4 != 0,
                chinese_hit: mask & 8 != 0,
                english_exact: mask & 16 != 0,
                english_prefix: mask & 32 != 0,
                mixed_span: mask & 64 != 0,
                latin_clause: mask & 128 != 0,
                dictionary_degraded: mask & 256 != 0,
            };
            let expected = reference_resolve(&evidence);
            assert_eq!(resolve(&evidence), expected, "mask={mask:#011b}");
            let decision = resolve_traced(&evidence);
            assert_eq!(decision.intent, expected, "mask={mask:#011b}");
            assert_eq!(
                decision.rule.intent(),
                decision.intent,
                "规则与意图必须一致 mask={mask:#011b}"
            );
        }
    }

    /// 同一条意图可以来自不同规则:混输消融必须能区分真正混合与完整拼音降级。
    #[test]
    fn mixed_intent_reports_which_rule_fired() {
        let mut span = evidence();
        span.mixed_span = true;
        span.english_exact = true;
        let decision = resolve_traced(&span);
        assert_eq!(decision.intent, InputIntent::Mixed);
        assert_eq!(decision.rule, IntentRule::MixedSpan);
        assert!(decision.is_mixed_path());

        let mut pinyin = evidence();
        pinyin.complete_pinyin = true;
        pinyin.english_prefix = true;
        let decision = resolve_traced(&pinyin);
        assert_eq!(decision.intent, InputIntent::Mixed);
        assert_eq!(decision.rule, IntentRule::EnglishWithCompletePinyin);
        assert!(decision.is_mixed_path());

        let mut degraded = evidence();
        degraded.complete_pinyin = true;
        degraded.dictionary_degraded = true;
        assert_eq!(
            resolve_traced(&degraded).rule,
            IntentRule::DegradedDictionary
        );

        // 可信中文整词与纠错读法各自有独立规则,但都判中文。
        let mut whole = evidence();
        whole.trusted_chinese_whole = true;
        let decision = resolve_traced(&whole);
        assert_eq!(decision.rule, IntentRule::TrustedChineseWhole);
        assert!(!decision.is_mixed_path());
        let mut correction = evidence();
        correction.chinese_correction = true;
        assert_eq!(
            resolve_traced(&correction).rule,
            IntentRule::ChineseCorrection
        );

        // 规则标签唯一且稳定,报告直接引用。
        let rules = [
            IntentRule::LatinClause,
            IntentRule::TrustedChineseWhole,
            IntentRule::ChineseCorrection,
            IntentRule::MixedSpan,
            IntentRule::ChineseHitCompletePinyin,
            IntentRule::EnglishWithCompletePinyin,
            IntentRule::DegradedDictionary,
            IntentRule::Unknown,
        ];
        let mut labels: Vec<&'static str> = rules.iter().map(|rule| rule.as_str()).collect();
        labels.sort_unstable();
        let unique = labels.len();
        labels.dedup();
        assert_eq!(labels.len(), unique);
    }
    #[test]
    fn latin_clause_detection_stops_at_chinese_or_punctuation() {
        assert!(continues_latin_clause("I use "));
        assert!(continues_latin_clause("It was useful. I "));
        assert!(!continues_latin_clause("我使用 GitHub "));
        assert!(!continues_latin_clause("请查看 example.org "));
        assert!(!continues_latin_clause("这不是"));
        assert!(!continues_latin_clause("I use"));
    }
}
