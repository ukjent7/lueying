//! Path-independent character transitions and segmentation-dependent lexical evidence.
use super::{Arc, Gram, tail};
use lueying_dict::conditional::automaton::StateId;
use lueying_dict::conditional::{CharHistory, ConditionalModel, SCALE};

#[derive(Clone, Hash, PartialEq, Eq)]
pub(super) struct History {
    pub(super) suffix: String,
    pub(super) single_word: bool,
    pub(super) chars: Option<lueying_dict::conditional::Prepared>,
    pub(super) last: Option<Arc<str>>,
}
impl History {
    pub fn new(gram: Option<&Gram>, left: &str, text: &str, last: Option<Arc<str>>) -> Self {
        Self {
            single_word: last.as_ref().is_some_and(|w| w.len() == text.len()),
            suffix: tail(left, text),
            chars: gram
                .and_then(Gram::conditional)
                .map(|m| m.prepare(CharHistory::from_parts(left, text))),
            last,
        }
    }
}
#[derive(Default, Clone, Copy)]
pub(super) struct Gain {
    pub total: f64,
    pub chars: f64,
    pub lexical: f64,
    pub word: f64,
    pub boundary: f64,
    /// 词级增益的来源:LYCL 左搭配(尾后缀 × 词)的加权前原值。
    pub left_gram: f64,
    /// 词级增益的来源:LYCM 词对增益。
    pub word_pair: f64,
    /// 词级增益的来源:LYCM 词对内部结构增量(虚拟增量)。
    pub virtual_delta: f64,
    /// 词级增益的来源:两段完整覆盖修正。
    pub full_cover: f64,
    /// 右边界来源:候选尾词与右侧开头词的搭配分。
    pub right_word: f64,
    /// 右边界来源:右文首字符的边界分(句末或续接)。
    pub right_char: f64,
    /// 右文是句末/空串时的句末概率本身;续接与无右文为 0。
    pub end_of_clause: f64,
}
impl Gain {
    pub fn add(self, b: Self) -> Self {
        Self {
            total: self.total + b.total,
            chars: self.chars + b.chars,
            lexical: self.lexical + b.lexical,
            word: self.word + b.word,
            boundary: self.boundary + b.boundary,
            left_gram: self.left_gram + b.left_gram,
            word_pair: self.word_pair + b.word_pair,
            virtual_delta: self.virtual_delta + b.virtual_delta,
            full_cover: self.full_cover + b.full_cover,
            right_word: self.right_word + b.right_word,
            right_char: self.right_char + b.right_char,
            end_of_clause: self.end_of_clause + b.end_of_clause,
        }
    }

    /// 只读诊断:两份增益的逐字段最大绝对差。
    ///
    /// 同一组证据走标量快路与完整组装时必须处处为 `0.0`;只在测试与基准里调用,
    /// 产品构建里整个函数不编译。
    // 只有单元测试会引用它;`perf-metrics` 基准构建里保留但不调用。
    #[allow(dead_code)]
    #[cfg(any(test, feature = "perf-metrics"))]
    pub(super) fn max_abs_diff(&self, other: &Self) -> f64 {
        [
            (self.total, other.total),
            (self.chars, other.chars),
            (self.lexical, other.lexical),
            (self.word, other.word),
            (self.boundary, other.boundary),
            (self.left_gram, other.left_gram),
            (self.word_pair, other.word_pair),
            (self.virtual_delta, other.virtual_delta),
            (self.full_cover, other.full_cover),
            (self.right_word, other.right_word),
            (self.right_char, other.right_char),
            (self.end_of_clause, other.end_of_clause),
        ]
        .iter()
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f64::max)
    }

    /// 转成跨 crate 诊断结构。只在按需物化完整增益时调用;热循环不碰这些字段。
    pub(super) fn evidence(self) -> lueying_ranking::LanguageEvidence {
        lueying_ranking::LanguageEvidence {
            char_score: self.chars,
            lexical: self.lexical,
            word_gain: self.word,
            left_gram: self.left_gram,
            word_pair: self.word_pair,
            virtual_delta: self.virtual_delta,
            full_cover: self.full_cover,
            boundary: self.boundary,
            right_word: self.right_word,
            right_char: self.right_char,
            end_of_clause: self.end_of_clause,
        }
    }
}

/// 一条尾历史的数值证据。字段顺序不影响结果:[`Language::assemble_evidence`] 把
/// 结合顺序写死在函数体里,与旧的逐项重算逐位相同。
#[derive(Default, Clone, Copy)]
pub(super) struct Evidence {
    /// 词内字符对数增益,已跨词累加。
    pub chars: f64,
    /// LYCL 左搭配(尾后缀 × 词)的最大分。
    pub left: f64,
    /// LYCM 词对增益。
    pub pair: f64,
    /// LYCM 词对内部结构增量。
    pub internal: f64,
    /// 候选尾词与右侧开头词的搭配分(`Gram::right_boundary_score`)。
    pub right_word: f64,
    /// 右文首字符的边界分(句末或续接)。
    pub right_char: f64,
    /// 句末/空右文时的句末概率本身;续接与无右文为 0。
    pub end_of_clause: f64,
}

/// 词尾的证据:旧路径留着四字历史,批量路径只留自动机状态。
///
/// 右边界(`end_of_clause` 与右侧首字的推进)两种形式都能算,且逐位相同。
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(super) enum CharEnd {
    History(CharHistory),
    State(StateId),
}

/// 右文首字符的分类。一次 `decode` 只分一次。
#[derive(Clone, Copy)]
pub(super) enum RightChar {
    /// 没有右文:不加边界分。
    Unknown,
    /// 右文是空串:半权句末。
    Empty,
    /// 右文以标点开头:完整句末。
    End,
    /// 右文以基本汉字开头:半权条件续接对数增益。ROOT 分数每次输入只算一次。
    Han { token: u16, root_logp_q: i32 },
    /// 其他开头字符:不加边界分。
    Other,
}

/// 右边界的一次预处理(§6.4)。
///
/// 旧路径在 `assemble` 里对每条尾历史重算右文首字符,包含一次 `advance(默认历史, 首字)`;
/// 这里把它移到每次 `decode` 一次。`Gram::right_boundary_score`(候选尾词 → 右侧开头词)
/// 是另一条规则,仍按词逐次查询,不并入这里。
pub(super) struct RightPlan<'a> {
    raw: Option<&'a str>,
    character: RightChar,
}

impl<'a> RightPlan<'a> {
    pub(super) fn new(right: Option<&'a str>, model: Option<&ConditionalModel>) -> Self {
        let character = match right {
            None => RightChar::Unknown,
            Some(text) => match text.chars().next() {
                None => RightChar::Empty,
                Some('。' | '！' | '？' | '!' | '?') => RightChar::End,
                Some(c) if ('一'..='鿿').contains(&c) => match model {
                    Some(model) => {
                        // `advance` 的取值都是 `k / 1024`(|k| < 2^18):乘回 SCALE 是
                        // 精确整数,存成 `i32` 再除回去逐位不变。
                        let logp = model.advance(&mut CharHistory::default(), c).logp;
                        let root_logp_q = (logp * SCALE).round() as i32;
                        debug_assert_eq!(
                            (f64::from(root_logp_q) / SCALE).to_bits(),
                            logp.to_bits()
                        );
                        RightChar::Han {
                            token: c as u16,
                            root_logp_q,
                        }
                    }
                    // 没有字符模型时尾历史没有字符证据,右文续接分从不参与组装。
                    None => RightChar::Other,
                },
                _ => RightChar::Other,
            },
        };
        Self {
            raw: right,
            character,
        }
    }

    /// 右文是否可能给出非零边界分。`Unknown` / `Other` 不进去重表。
    #[inline]
    pub(super) fn has_char_bonus(&self) -> bool {
        matches!(
            self.character,
            RightChar::Empty | RightChar::End | RightChar::Han { .. }
        )
    }

    /// 右文首字符加在词尾 `end` 上的边界分,连同可单独报告的句末分。
    ///
    /// 每一支都与旧 `assemble` 里的写法逐位相同:句末分只做一次 clamp;续接分支仍是
    /// `advanced(end) - advanced(默认历史)`,先减后 clamp,最后半权。
    pub(super) fn char_bonus_parts(&self, model: &ConditionalModel, end: CharEnd) -> (f64, f64) {
        match self.character {
            RightChar::Unknown | RightChar::Other => (0., 0.),
            RightChar::Empty => {
                let end_of_clause = closed(model, end);
                (0.5 * end_of_clause, end_of_clause)
            }
            RightChar::End => {
                let end_of_clause = closed(model, end);
                (end_of_clause, end_of_clause)
            }
            RightChar::Han { token, root_logp_q } => {
                let advanced = advanced(model, end, token);
                let root = f64::from(root_logp_q) / SCALE;
                (0.5 * (advanced - root).clamp(-3., 3.), 0.)
            }
        }
    }

    /// 右文首字符加在词尾 `end` 上的边界分。
    #[inline]
    pub(super) fn char_bonus(&self, model: &ConditionalModel, end: CharEnd) -> f64 {
        self.char_bonus_parts(model, end).0
    }

    /// 一次 decode 构造的右文原文。右文只有最后一列参与组装,`build_column` 用它判断。
    #[inline]
    pub(super) fn raw(&self) -> Option<&'a str> {
        self.raw
    }

    /// 只读诊断:本次右文落在哪一支。
    ///
    /// 生产默认路径(内部列没有右文)必须落在 [`RightKind::Unknown`]:实验性的末列 R
    /// 预备默认关闭,只有最后一列真有右文时才可能给出边界分。
    // 只有单元测试会引用它;`perf-metrics` 基准构建里保留但不调用。
    #[allow(dead_code)]
    #[cfg(any(test, feature = "perf-metrics"))]
    pub(super) fn kind(&self) -> RightKind {
        match self.character {
            RightChar::Unknown => RightKind::Unknown,
            RightChar::Empty => RightKind::Empty,
            RightChar::End => RightKind::End,
            RightChar::Han { .. } => RightKind::Han,
            RightChar::Other => RightKind::Other,
        }
    }

    /// 只读诊断:右文首字符是基本汉字时预先算好的 ROOT 分;其余分支为 `None`。
    // 只有单元测试会引用它;`perf-metrics` 基准构建里保留但不调用。
    #[allow(dead_code)]
    #[cfg(any(test, feature = "perf-metrics"))]
    pub(super) fn root_logp_q(&self) -> Option<i32> {
        match self.character {
            RightChar::Han { root_logp_q, .. } => Some(root_logp_q),
            _ => None,
        }
    }
}

/// [`RightChar`] 的可比较标签,只用于只读诊断与测试断言。
// 只有单元测试会引用它;`perf-metrics` 基准构建里保留但不调用。
#[allow(dead_code)]
#[cfg(any(test, feature = "perf-metrics"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RightKind {
    /// 没有右文:不加边界分。
    Unknown,
    /// 右文是空串:半权句末。
    Empty,
    /// 右文以标点开头:完整句末。
    End,
    /// 右文以基本汉字开头:半权条件续接对数增益。
    Han,
    /// 其他开头字符,或没有字符模型。
    Other,
}

/// 句末分。历史与状态两种形式的取值逐位相同。
fn closed(model: &ConditionalModel, end: CharEnd) -> f64 {
    match end {
        CharEnd::History(history) => model.end_of_clause(history),
        CharEnd::State(state) => model
            .automaton()
            .expect("state evidence requires index")
            .end_of_clause_at(state),
    }
}

/// 从词尾推进一个 token 的对数概率。
fn advanced(model: &ConditionalModel, end: CharEnd, token: u16) -> f64 {
    match end {
        CharEnd::History(mut history) => {
            let c = char::from_u32(u32::from(token)).expect("token 来自右文首字符");
            model.advance(&mut history, c).logp
        }
        CharEnd::State(state) => {
            let automaton = model.automaton().expect("state evidence requires index");
            f64::from(automaton.step(state, token).logp_q) / SCALE
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Language<'a>(pub Option<&'a Gram>);
impl<'a> Language<'a> {
    #[inline]
    pub(super) fn gram(self) -> Option<&'a Gram> {
        self.0
    }

    #[inline]
    pub(super) fn conditional(self) -> Option<&'a ConditionalModel> {
        self.0.and_then(Gram::conditional)
    }

    /// 候选尾词与右侧开头词的搭配分。只依赖词本身,可在同一节点的尾历史间复用。
    #[inline]
    pub(super) fn right_word(self, word: &str, right: Option<&str>) -> f64 {
        match (self.0, right) {
            (Some(gram), Some(right)) => gram.right_boundary_score(word, right),
            _ => 0.,
        }
    }

    /// 把已经算好的证据组装成路径增益(§6.5)。
    ///
    /// 有 LYCM 时只用这一条算术链:先右边界求和,再整词覆盖修正,再词增益,最后总增益。
    /// 顺序写死在这里,调用方无论按什么顺序缓存证据,结果都逐位相同。
    #[inline]
    pub(super) fn assemble_evidence(
        self,
        h: &History,
        word_chars: usize,
        lexical: f64,
        complete: bool,
        e: Evidence,
    ) -> Gain {
        let boundary = boundary_gain(e);
        let whole = full_cover(h, complete, e.internal);
        let word_gain = word_gain(e, whole);
        let total = total_gain(e.chars, word_chars, lexical, word_gain, boundary);
        Gain {
            total,
            chars: e.chars,
            lexical,
            word: word_gain,
            boundary,
            left_gram: e.left,
            word_pair: e.pair,
            virtual_delta: e.internal,
            full_cover: whole,
            right_word: e.right_word,
            right_char: e.right_char,
            end_of_clause: e.end_of_clause,
        }
    }

    /// 路径标量总增益。热循环只调这个函数,不构造完整 [`Gain`]。
    #[inline]
    pub(super) fn assemble_total(
        self,
        h: &History,
        word_chars: usize,
        lexical: f64,
        complete: bool,
        e: Evidence,
    ) -> f64 {
        let boundary = boundary_gain(e);
        let whole = full_cover(h, complete, e.internal);
        let word_gain = word_gain(e, whole);
        total_gain(e.chars, word_chars, lexical, word_gain, boundary)
    }

    /// 只读校验钩子:同一组证据分别走标量快路 [`Self::assemble_total`] 与完整组装
    /// [`Self::assemble_evidence`],返回两条算术链总分的绝对差。
    ///
    /// 正常输入恒为 `0.0`(逐位相同)。只在测试与基准里调用,不进热循环。
    // 只有单元测试会引用它;`perf-metrics` 基准构建里保留但不调用。
    #[allow(dead_code)]
    #[cfg(any(test, feature = "perf-metrics"))]
    pub(super) fn assemble_total_delta(
        self,
        h: &History,
        word_chars: usize,
        lexical: f64,
        complete: bool,
        e: Evidence,
    ) -> f64 {
        let total = self.assemble_total(h, word_chars, lexical, complete, e);
        let full = self
            .assemble_evidence(h, word_chars, lexical, complete, e)
            .total;
        (total - full).abs()
    }

    /// 单条尾历史的完整增益。保留为公共兼容入口:批量路径见
    /// [`super::batch::score_source_group`],两者逐位相同。
    ///
    /// 没有 Gram 时返回词面先验;没有 LYCM 时维持 `total = left + right_word`。
    #[inline]
    pub fn gain(
        self,
        h: &History,
        word: &str,
        word_chars: usize,
        lexical: f64,
        right: Option<&str>,
        complete: bool,
    ) -> Gain {
        let Some(gram) = self.0 else {
            return Gain {
                lexical,
                ..Gain::default()
            };
        };
        let left = gram.left_transition(&h.suffix, word);
        let right_word = self.right_word(word, right);
        let Some(model) = gram.conditional() else {
            return Gain {
                total: left + right_word,
                lexical,
                word: left,
                boundary: right_word,
                left_gram: left,
                right_word,
                ..Gain::default()
            };
        };
        let (pair, internal) = h
            .last
            .as_deref()
            .map_or((0., 0.), |last| model.word_gain(last, word));
        let (end, chars) = model.score_prepared(h.chars.expect("conditional history"), word);
        let (right_char, end_of_clause) =
            RightPlan::new(right, Some(model)).char_bonus_parts(model, CharEnd::History(end));
        self.assemble_evidence(
            h,
            word_chars,
            lexical,
            complete,
            Evidence {
                chars,
                left,
                pair,
                internal,
                right_word,
                right_char,
                end_of_clause,
            },
        )
    }
}

/// 右边界合计。顺序与旧 `assemble` 一致:先右词,再右字。
#[inline]
fn boundary_gain(e: Evidence) -> f64 {
    let mut boundary = e.right_word;
    boundary += e.right_char;
    boundary
}

/// Virtual counts can attest the entire input as a two-piece phrase.
/// Only a complete cover gets this lexical correction. Applying it at
/// every join rewards overlapping, mutually incompatible splits.
#[inline]
fn full_cover(h: &History, complete: bool, internal: f64) -> f64 {
    if h.single_word && complete {
        1.15 * internal * (internal / 3.).clamp(0., 1.).powi(2)
    } else {
        0.
    }
}

#[inline]
fn word_gain(e: Evidence, whole: f64) -> f64 {
    0.65 * e.left + 0.35 * (e.pair + e.internal) + whole
}

/// Node already contributes the unscaled lexical prior. Center character
/// logp for paths which consume the same keys with different syllable counts.
#[inline]
fn total_gain(chars: f64, word_chars: usize, lexical: f64, word_gain: f64, boundary: f64) -> f64 {
    0.65 * (chars + 3. * word_chars as f64) - 0.50 * lexical + word_gain + boundary
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history(single_word: bool) -> History {
        History {
            suffix: String::new(),
            single_word,
            chars: None,
            last: None,
        }
    }

    /// 标量快路 `assemble_total` 与完整组装 `assemble_evidence` 必须逐位同分。
    ///
    /// 生产默认路由只调前者;后者是正确性参考。两条链的差别只在「要不要留下明细」,
    /// 一共取一批历史 × 证据组合把差压满。
    #[test]
    fn scalar_total_matches_full_assembly() {
        let language: Language<'_> = Language(None);
        let samples = [
            evidence(),
            Evidence::default(),
            Evidence {
                chars: -7.5,
                left: 3.0,
                pair: -1.25,
                internal: 0.,
                right_word: 0.,
                right_char: 0.,
                end_of_clause: 0.,
            },
            Evidence {
                chars: 0.125,
                left: 0.,
                pair: 0.,
                internal: 6.,
                right_word: -0.5,
                right_char: 1.75,
                end_of_clause: 2.5,
            },
        ];
        for sample in samples {
            for complete in [false, true] {
                for single_word in [false, true] {
                    for word_chars in [1usize, 2, 8] {
                        for lexical in [-1.5, 0., 0.75] {
                            let h = history(single_word);
                            let delta = language.assemble_total_delta(
                                &h,
                                word_chars,
                                lexical,
                                complete,
                                sample,
                            );
                            assert!(delta <= 1e-6, "分差超限 {delta}");
                            assert_eq!(delta, 0.0, "标量快路必须与完整组装逐位相同");
                            let full = language.assemble_evidence(
                                &h,
                                word_chars,
                                lexical,
                                complete,
                                sample,
                            );
                            let again = language.assemble_evidence(
                                &h,
                                word_chars,
                                lexical,
                                complete,
                                sample,
                            );
                            assert_eq!(full.max_abs_diff(&again), 0.0);
                        }
                    }
                }
            }
        }
    }

    /// 右文分支的只读标签:没有右文时必须落在 `Unknown`(末列 R 预备默认关闭)。
    #[test]
    fn right_kind_labels_without_a_model() {
        assert_eq!(RightPlan::new(None, None).kind(), RightKind::Unknown);
        assert_eq!(RightPlan::new(Some(""), None).kind(), RightKind::Empty);
        assert_eq!(RightPlan::new(Some("。"), None).kind(), RightKind::End);
        assert_eq!(RightPlan::new(Some("！"), None).kind(), RightKind::End);
        // 没有字符模型时基本汉字开头也只当普通字符:续接分从不参与组装。
        assert_eq!(RightPlan::new(Some("计算"), None).kind(), RightKind::Other);
        assert_eq!(RightPlan::new(Some("abc"), None).kind(), RightKind::Other);
        assert_eq!(RightPlan::new(None, None).root_logp_q(), None);
        assert!(!RightPlan::new(None, None).has_char_bonus());
        assert!(!RightPlan::new(Some("abc"), None).has_char_bonus());
    }

    fn evidence() -> Evidence {
        Evidence {
            chars: -1.25,
            left: 0.5,
            pair: 0.25,
            internal: 0.75,
            right_word: 0.125,
            right_char: 0.0625,
            end_of_clause: 0.03125,
        }
    }

    #[test]
    fn materialized_details_sum_to_the_same_gain() {
        let history = History {
            suffix: String::new(),
            single_word: true,
            chars: None,
            last: None,
        };
        let language: Language<'_> = Language(None);
        let e = evidence();
        let (word_chars, lexical, complete) = (3, 0.5, true);
        let gain = language.assemble_evidence(&history, word_chars, lexical, complete, e);
        let total = language.assemble_total(&history, word_chars, lexical, complete, e);
        assert_eq!(gain.total.to_bits(), total.to_bits());
        assert_eq!(gain.chars.to_bits(), e.chars.to_bits());
        assert_eq!(gain.lexical.to_bits(), lexical.to_bits());
        assert_eq!(gain.left_gram.to_bits(), e.left.to_bits());
        assert_eq!(gain.word_pair.to_bits(), e.pair.to_bits());
        assert_eq!(gain.virtual_delta.to_bits(), e.internal.to_bits());
        assert_eq!(gain.right_word.to_bits(), e.right_word.to_bits());
        assert_eq!(gain.right_char.to_bits(), e.right_char.to_bits());
        assert_eq!(gain.end_of_clause.to_bits(), e.end_of_clause.to_bits());
        assert_eq!(
            gain.full_cover.to_bits(),
            full_cover(&history, complete, e.internal).to_bits()
        );
        assert_eq!(
            gain.boundary.to_bits(),
            (gain.right_word + gain.right_char).to_bits()
        );
        assert_eq!(
            gain.word.to_bits(),
            (0.65 * gain.left_gram
                + 0.35 * (gain.word_pair + gain.virtual_delta)
                + gain.full_cover)
                .to_bits()
        );
        assert_eq!(
            gain.total.to_bits(),
            (0.65 * (gain.chars + 3. * word_chars as f64) - 0.50 * gain.lexical
                + gain.word
                + gain.boundary)
                .to_bits()
        );
    }

    #[test]
    fn gain_addition_keeps_every_detail() {
        let left = Gain {
            total: 1.,
            chars: 2.,
            lexical: 3.,
            word: 4.,
            boundary: 5.,
            left_gram: 6.,
            word_pair: 7.,
            virtual_delta: 8.,
            full_cover: 9.,
            right_word: 10.,
            right_char: 11.,
            end_of_clause: 12.,
        };
        let right = Gain {
            total: 0.5,
            chars: 0.25,
            lexical: 0.125,
            word: 0.0625,
            boundary: 0.03125,
            left_gram: 0.015625,
            word_pair: 0.0078125,
            virtual_delta: 0.00390625,
            full_cover: 0.001953125,
            right_word: 0.0009765625,
            right_char: 0.00048828125,
            end_of_clause: 0.000244140625,
        };
        let sum = left.add(right);
        assert_eq!(sum.total.to_bits(), (left.total + right.total).to_bits());
        assert_eq!(sum.chars.to_bits(), (left.chars + right.chars).to_bits());
        assert_eq!(
            sum.lexical.to_bits(),
            (left.lexical + right.lexical).to_bits()
        );
        assert_eq!(sum.word.to_bits(), (left.word + right.word).to_bits());
        assert_eq!(
            sum.boundary.to_bits(),
            (left.boundary + right.boundary).to_bits()
        );
        assert_eq!(
            sum.left_gram.to_bits(),
            (left.left_gram + right.left_gram).to_bits()
        );
        assert_eq!(
            sum.word_pair.to_bits(),
            (left.word_pair + right.word_pair).to_bits()
        );
        assert_eq!(
            sum.virtual_delta.to_bits(),
            (left.virtual_delta + right.virtual_delta).to_bits()
        );
        assert_eq!(
            sum.full_cover.to_bits(),
            (left.full_cover + right.full_cover).to_bits()
        );
        assert_eq!(
            sum.right_word.to_bits(),
            (left.right_word + right.right_word).to_bits()
        );
        assert_eq!(
            sum.right_char.to_bits(),
            (left.right_char + right.right_char).to_bits()
        );
        assert_eq!(
            sum.end_of_clause.to_bits(),
            (left.end_of_clause + right.end_of_clause).to_bits()
        );
    }
}
