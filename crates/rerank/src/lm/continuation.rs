//! 右文续写评分(蓝图 5B.2)。
//!
//! 规格把右文增益定义为
//!
//! ```text
//! G_R = clamp((log P(R_1..k | L, C) - log P(R_1..k | L)) / max(1, k), -4, 4)
//! ```
//!
//! 本模块只生产两个累计对数概率与真实 token 数;除法与钳位在
//! [`lueying_ranking::ModelEvidence::right_continuation_gain`],因为那是纯数据计算,
//! 属于 ranking 的证据层。
//!
//! 三条约束落在本模块:
//!
//! * 未知右文、已知空右文与实际正文严格区分:前两者不产生任何右文特征。
//! * 右文只取连续已知的短前缀:首字未知取消该侧,中途未知截断到此前的前缀,
//!   返回的 `k` 永远是真实有效的 token 数。
//! * 共享左文 KV:基调 `log P(R|L)` 每次请求只算一次,候选只在各自末端状态后
//!   追加同一段右文。右文分支的 KV、终态与累计分只活在本函数的局部变量里,
//!   不写回 [`crate::lm::Reranker`] 的前缀缓存,下一键的左前缀因此与从未跑过
//!   右文时逐比特相同。

use std::sync::Arc;

use lueying_ranking::ContextSide;

use crate::lm::forward::{BatchContext, BatchRow, BatchScratch, HiddenState, Prefix};
use crate::lm::model::SentenceModel;
use crate::lm::reranker::COMPARED;

/// 默认最多给多少条候选追加右文。
///
/// 取 [`COMPARED`],即既有裁决在真实按键上测到的可比候选上限。右文只是同一场
/// 比较的另一个特征,不该比主体比较看到更多候选;准入前的 384 条候选不可能
/// 全部续写(规格 5B.2:「禁止对 384 条全部无条件追加长序列」)。
pub(crate) const DEFAULT_MAX_RIGHT_CANDIDATES: usize = COMPARED;

/// 默认最多续写多少个右文字符。
///
/// 右文是光标后紧邻的正文。中文词长以 1–2 字为主,6 字已经覆盖「计算结果」这类
/// 常见短语的边界;更长的右文对判断候选边界的边际信息很低,而前向成本按
/// token 数线性增长。规格 5B.2 因此要求首版只做「短右文」。
pub(crate) const DEFAULT_MAX_RIGHT_TOKENS: usize = 6;

/// 一次右文续写的完整结果。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RightContinuationTotals {
    /// 基调 `log P(R_{1:k} | L)`,所有候选共用,只算一次。
    pub(crate) baseline_logp_sum: f32,
    /// 每条候选的 `(log P(R_{1:k} | L, C), k)`,顺序与调用方一致。
    pub(crate) candidates: Vec<(f32, u32)>,
    /// 实际续写的右文 token 数(`k`),受模型窗口与预算共同限制。
    pub(crate) tokens: u32,
}

/// 右侧正文的连续已知前缀。
///
/// `Unknown`(没取到)与 `Known("")`(确认是空)都返回 `None`:两种状态对边界判断
/// 不同,但都没有正文可续写,不能凭空给出特征。
///
/// `Known(text)` 只取前 `max_tokens` 个字,并在此之上按模型词表截断:
///
/// * 首字未知:取消整侧特征(`None`),不把 `<unk>` 的概率当证据。
/// * 中途未知:截断到此前连续已知的前缀,`k` 是真实 token 数。
pub(crate) fn right_prefix(
    model: &SentenceModel,
    right: &ContextSide,
    max_tokens: usize,
) -> Option<Vec<u32>> {
    let text = match right {
        // 没取到这一侧:既不能当成「有正文」,也不能当成「确认没有」。
        ContextSide::Unknown => return None,
        // 确认这一侧为空:没有正文可续写。
        ContextSide::Known(text) if text.is_empty() => return None,
        ContextSide::Known(text) => text,
    };
    if max_tokens == 0 {
        return None;
    }
    let mut tokens = Vec::with_capacity(text.chars().count().min(max_tokens));
    for (index, character) in text.chars().take(max_tokens).enumerate() {
        match model.token(character) {
            Some(token) => tokens.push(token),
            None if index == 0 => return None,
            None => break,
        }
    }
    (!tokens.is_empty()).then_some(tokens)
}

/// 在共享左文 KV 下给每条候选追加同一段右文。
///
/// `longest` 必须与主体评分用的一致:[`SentenceModel::prefix_tokens`] 按最长候选裁
/// 左文窗口,传同一个值才能复用同一份左文 KV,也才不会为了右文而挤掉左文。
/// 右文自身再受位置表余量限制:放不下就缩减 `k`,而不是把位置压到窗口末端。
///
/// 返回 `None` 表示这一帧不该有右文特征(没有右文、没有候选、窗口连一个右文
/// token 都放不下);调用方据此保持 `None` / `0`,绝不写 0.0 伪装。
pub(crate) fn score(
    model: &SentenceModel,
    prefix: &Prefix<'_>,
    longest: usize,
    candidates: &[&str],
    right: &[u32],
    scratch: &mut BatchScratch,
) -> Option<RightContinuationTotals> {
    if candidates.is_empty() || right.is_empty() {
        return None;
    }
    let room = model.config.context.saturating_sub(prefix.length + longest);
    let k = right.len().min(room);
    if k == 0 {
        return None;
    }
    let right = &right[..k];
    let tails: Vec<Vec<u32>> = candidates
        .iter()
        .map(|text| model.encode_limited(text, longest))
        .collect();
    // 空候选没有末端状态可以续写;调用方保证不会传进来,这里只守住对齐。
    if tails.iter().any(Vec::is_empty) {
        return None;
    }

    let mut contexts = vec![BatchContext::default()];
    let mut rows: Vec<BatchRow> = Vec::new();
    // 基调:同一段右文直接接在左文之后。前 k-1 个 token 要前向(它们是预测下一个
    // token 的状态),最后一个只读概率,与前缀评分的省算方式一致。
    for (depth, &token) in right[..k - 1].iter().enumerate() {
        rows.push(BatchRow {
            token,
            parent: depth.checked_sub(1),
            depth,
            context: 0,
        });
    }
    // 候选:先跑完自己整条路径(共享左文 KV + 候选路径),再追加同一段右文。
    let mut ends = Vec::with_capacity(tails.len());
    for tail in &tails {
        let context = contexts.len();
        contexts.push(BatchContext::default());
        let mut parent = None;
        for (depth, &token) in tail.iter().enumerate() {
            rows.push(BatchRow {
                token,
                parent,
                depth,
                context,
            });
            parent = Some(rows.len() - 1);
        }
        let end = parent.expect("tail was checked to be non-empty");
        for (offset, &token) in right[..k - 1].iter().enumerate() {
            rows.push(BatchRow {
                token,
                parent,
                depth: tail.len() + offset,
                context,
            });
            parent = Some(rows.len() - 1);
        }
        ends.push(end);
    }

    let states = model.run_batch_reusing(prefix, &contexts, &rows, scratch);
    let width = model.config.n_embd;
    let hidden: Vec<Arc<HiddenState>> = states
        .hidden
        .chunks_exact(width)
        .map(|row| Arc::new(HiddenState::new(row.to_vec())))
        .collect();

    // 读分之前把真正要用到的隐藏状态一起归一化,与批式候选路径同一做法:只有
    // 基调的前 k-1 行、每条候选的末端状态与它的右文行会被读到,其余候选路径行
    // 只用来传递位置,不必为它们投影整张词表。
    let mut needed: Vec<usize> = (0..k - 1).collect();
    for &end in &ends {
        needed.extend(end..end + k);
    }
    let mut pending: Vec<&Arc<HiddenState>> = Vec::new();
    if prefix.last_hidden.log_normalizer.get().is_none() {
        pending.push(&prefix.last_hidden);
    }
    for &row in &needed {
        let state = &hidden[row];
        if state.log_normalizer.get().is_none()
            && !pending.iter().any(|seen| Arc::ptr_eq(seen, state))
        {
            pending.push(state);
        }
    }
    if !pending.is_empty() && !model.variant.self_normalized {
        let mut gathered = Vec::with_capacity(pending.len() * width);
        for state in &pending {
            gathered.extend_from_slice(&state.values);
        }
        let mut normalizers = Vec::with_capacity(pending.len());
        model.log_normalizers_into(&gathered, &mut normalizers);
        for (state, normalizer) in pending.iter().zip(normalizers) {
            let _ = state.log_normalizer.set(normalizer);
        }
    }

    // 基调的右文 token j-1 就是第 j-1 行(context 0),候选的右文 token j-1 紧随
    // 各自末端状态:`end + j` 是预测 `right[j]` 的那一行。
    let mut baseline = model.log_probability(&prefix.last_hidden, right[0]);
    for j in 1..k {
        baseline += model.log_probability(&hidden[j - 1], right[j]);
    }
    let mut candidates = Vec::with_capacity(ends.len());
    for end in ends {
        let mut sum = model.log_probability(&hidden[end], right[0]);
        for j in 1..k {
            sum += model.log_probability(&hidden[end + j], right[j]);
        }
        candidates.push((sum, k as u32));
    }

    Some(RightContinuationTotals {
        baseline_logp_sum: baseline,
        candidates,
        tokens: k as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::lm::fixtures::rerank_model;

    fn tokens(model: &SentenceModel, text: &str) -> Vec<u32> {
        text.chars()
            .map(|character| model.token(character).expect("fixture knows the character"))
            .collect()
    }

    /// 朴素逐序列前向:一条候选一条序列,序列就是 `L + C + R`。
    ///
    /// 前 `skip` 个 token 属于候选主体,只把右文部分的逐项对数概率按顺序累加,
    /// 累加顺序与 [`score`] 相同,所以结果应当逐比特一致。
    fn naive_window(
        model: &SentenceModel,
        prefix: &Prefix<'_>,
        tokens: &[u32],
        skip: usize,
    ) -> f32 {
        let states =
            model.run_tail_states(prefix.length, &prefix.keys, &prefix.values, None, tokens);
        let state = |index: usize| {
            if index == 0 {
                &prefix.last_hidden
            } else {
                &states.hidden[index - 1]
            }
        };
        let mut sum = model.log_probability(state(skip), tokens[skip]);
        for (index, &token) in tokens.iter().enumerate().skip(skip + 1) {
            sum += model.log_probability(state(index), token);
        }
        sum
    }

    fn naive(
        model: &SentenceModel,
        context: &str,
        longest: usize,
        candidates: &[&str],
        right: &[u32],
    ) -> (f32, Vec<f32>) {
        let prefix = model.run_prefix(&model.prefix_tokens(context, longest));
        let baseline = naive_window(model, &prefix, right, 0);
        let sums = candidates
            .iter()
            .map(|text| {
                let mut sequence = model.encode(text);
                let skip = sequence.len();
                sequence.extend_from_slice(right);
                naive_window(model, &prefix, &sequence, skip)
            })
            .collect();
        (baseline, sums)
    }

    #[test]
    fn unknown_and_known_empty_right_sides_produce_no_feature() {
        let model = rerank_model();
        for side in [ContextSide::Unknown, ContextSide::Known(String::new())] {
            assert_eq!(
                right_prefix(&model, &side, DEFAULT_MAX_RIGHT_TOKENS),
                None,
                "{side:?} must not invent a right continuation"
            );
        }
        assert_eq!(
            right_prefix(&model, &ContextSide::Known("你吗".into()), 0),
            None,
            "a zero budget asks for no right continuation"
        );
    }

    #[test]
    fn right_only_context_still_yields_a_prefix() {
        let model = rerank_model();
        // RightOnly:左文确认为空,右文有正文。
        assert_eq!(
            right_prefix(
                &model,
                &ContextSide::Known("你吗".into()),
                DEFAULT_MAX_RIGHT_TOKENS
            ),
            Some(tokens(&model, "你吗"))
        );
        // Both:左右都有正文;右文一侧的取值与左文无关。
        assert_eq!(
            right_prefix(
                &model,
                &ContextSide::Known("好吗".into()),
                DEFAULT_MAX_RIGHT_TOKENS
            ),
            Some(tokens(&model, "好吗"))
        );
    }

    #[test]
    fn an_unknown_first_right_character_cancels_the_side() {
        let model = rerank_model();
        assert_eq!(
            right_prefix(
                &model,
                &ContextSide::Known("x你".into()),
                DEFAULT_MAX_RIGHT_TOKENS
            ),
            None
        );
        assert_eq!(
            right_prefix(
                &model,
                &ContextSide::Known("bad".into()),
                DEFAULT_MAX_RIGHT_TOKENS
            ),
            None
        );
    }

    #[test]
    fn an_unknown_character_midway_truncates_to_the_known_prefix() {
        let model = rerank_model();
        assert_eq!(
            right_prefix(
                &model,
                &ContextSide::Known("你x吗".into()),
                DEFAULT_MAX_RIGHT_TOKENS
            ),
            Some(tokens(&model, "你"))
        );
        let prefix = right_prefix(
            &model,
            &ContextSide::Known("你吗x好".into()),
            DEFAULT_MAX_RIGHT_TOKENS,
        )
        .expect("the known prefix survives");
        assert_eq!(prefix.len(), 2, "k is the real number of right tokens");
        assert_eq!(prefix, tokens(&model, "你吗"));
    }

    #[test]
    fn the_right_prefix_is_bounded_by_the_token_cap() {
        let model = rerank_model();
        let all = tokens(&model, "你吗好吗");
        for cap in 1..=4 {
            let prefix = right_prefix(&model, &ContextSide::Known("你吗好吗".into()), cap)
                .expect("a capped prefix is still a prefix");
            assert_eq!(prefix, all[..cap], "cap {cap} must take exactly that much");
        }
    }

    #[test]
    fn shared_batch_matches_a_naive_per_sequence_forward() {
        let model = rerank_model();
        let context = "我";
        let candidates = ["你好", "很好", "你吗"];
        let right = tokens(&model, "吗你");
        let longest = candidates
            .iter()
            .map(|text| text.chars().count())
            .max()
            .unwrap();
        let prefix = model.run_prefix(&model.prefix_tokens(context, longest));
        let totals = score(
            &model,
            &prefix,
            longest,
            &candidates,
            &right,
            &mut BatchScratch::default(),
        )
        .expect("the fixture has room for two right characters");
        assert_eq!(totals.tokens, 2);
        assert_eq!(totals.candidates.len(), candidates.len());

        let (baseline, sums) = naive(&model, context, longest, &candidates, &right);
        assert_eq!(
            totals.baseline_logp_sum.to_bits(),
            baseline.to_bits(),
            "log P(R|L) must be the naive one"
        );
        for (index, (&(sum, count), expected)) in totals.candidates.iter().zip(&sums).enumerate() {
            assert_eq!(count, 2);
            assert_eq!(
                sum.to_bits(),
                expected.to_bits(),
                "candidate {index} log P(R|L,C) moved from the naive forward"
            );
        }
    }

    #[test]
    fn a_single_right_token_needs_no_extra_forward_rows() {
        let model = rerank_model();
        let candidates = ["你好", "很好"];
        let right = tokens(&model, "吗");
        let prefix = model.run_prefix(&model.prefix_tokens("我", 2));
        let totals = score(
            &model,
            &prefix,
            2,
            &candidates,
            &right,
            &mut BatchScratch::default(),
        )
        .expect("one right token fits");
        let (baseline, sums) = naive(&model, "我", 2, &candidates, &right);
        assert_eq!(totals.baseline_logp_sum.to_bits(), baseline.to_bits());
        for (&(sum, count), expected) in totals.candidates.iter().zip(&sums) {
            assert_eq!(count, 1);
            assert_eq!(sum.to_bits(), expected.to_bits());
        }
    }

    #[test]
    fn the_right_side_yields_nothing_when_the_window_is_full() {
        let model = rerank_model();
        let longest = 2;
        // 左文占满 8 个位置,候选主体刚好放下,右文一个 token 也放不下。
        let prefix = model.run_prefix(&model.prefix_tokens("吗好吗好吗你", longest));
        let room = model.config.context - prefix.length - longest;
        assert_eq!(room, 0);
        assert_eq!(
            score(
                &model,
                &prefix,
                longest,
                &["你好"],
                &tokens(&model, "吗"),
                &mut BatchScratch::default(),
            ),
            None
        );
    }
}
