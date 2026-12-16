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

/// 按 11.3 的确定性表判定输入意图。
pub fn resolve(evidence: &IntentEvidence) -> InputIntent {
    if evidence.latin_clause && evidence.english() {
        return InputIntent::English;
    }
    if evidence.trusted_chinese_whole || evidence.chinese_correction {
        return InputIntent::Chinese;
    }
    // 真正的混合跨度是强证据:中文可靠整词/纠错仍优先,但没有可信中文
    // 整词时,混合路径应当正常竞争,而不是被“完整拼音”一概判成中文。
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
