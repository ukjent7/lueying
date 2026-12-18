//! 纯神经评分服务:只把候选文本变成模型证据,不做名次、准入或学习决策。
//!
//! Phase 5B 把神经模型从「决定谁排第一」拆成「报告它看到了什么」。本模块因此:
//!
//! * 填 5B.1 的左文主体分(`candidate_logp_sum`、`candidate_tokens`、
//!   `known_ratio`),以及 5B.2 的右文续写分(`right_logp_sum`、
//!   `right_baseline_logp_sum`、`right_tokens`)。双向与意图分项保持 `None`,
//!   留给 Phase 8 与 Phase 6。
//! * 右文只在调用方同时声明了「模型支持」(`ModelCapabilities::supports_right_context`)
//!   与「本帧允许」(`ScoreBudget::allow_right_context`)时计算;未知右文与已知
//!   空右文都不产生右文特征。
//! * 不因首位是可信整词、锁定/置顶或含未知字符而放弃整批评分。模型读不了的
//!   候选显式返回 `candidate_logp_sum: None` 与真实 `known_ratio`,其余可编码
//!   候选照常评分。
//! * 不发明确次、不写 `NeuralCache` 短期记忆分;短期个人证据由个人证据层保存。
//! * 只按 [`ScoreBudget`] 的候选数、Trie 节点数与右文上限截断,并如实标记完成程度。
//!
//! 推理复用 [`Reranker`] 的共享左文 KV 与候选批量评分:同一批候选共用一次前缀
//! 计算,累计对数概率与 token 数直接从该批的运行结果读取。右文续写接在同一份
//! 左文 KV 之后,基调 `log P(R|L)` 只算一次,右文分支不得写回下一键的前缀缓存。

use std::collections::HashSet;
use std::sync::Arc;

use lueying_ranking::{CompletionStatus, ModelEvidence, ScoreBatch, ScoreCandidate, ScoreRequest};

use crate::lm::continuation::{self, DEFAULT_MAX_RIGHT_CANDIDATES, DEFAULT_MAX_RIGHT_TOKENS};
use crate::lm::{Reranker, SentenceModel};

/// 一个会话独占的纯评分服务。
///
/// 内部持有 [`Reranker`],所以跨按键的共享左文 KV 仍然生效;模型权重只读,
/// 多个会话可以共享同一份 [`SentenceModel`]。
pub struct NeuralScorer {
    reranker: Reranker,
    model_revision: u64,
}

impl NeuralScorer {
    /// `model_revision` 必须非 0;为 0 时服务只返回未评分证据并标记
    /// [`CompletionStatus::Unavailable`],不会伪装出分数。
    pub fn new(model: Arc<SentenceModel>, model_revision: u64) -> Self {
        Self {
            reranker: Reranker::new(model),
            model_revision,
        }
    }

    /// 当前评分服务使用的模型版本。
    pub fn model_revision(&self) -> u64 {
        self.model_revision
    }

    /// 归还空闲的推理工作区;跨按键共享的左文 KV 与历史保留。
    pub fn release(&mut self) {
        self.reranker.release_workspace();
    }

    /// 评分一个请求。返回顺序与请求的候选顺序一致,超出预算的尾项不返回。
    pub fn score_request(&mut self, request: &ScoreRequest) -> ScoreBatch {
        self.score_inner(request, None).expect("uninterruptible")
    }

    /// Cancellation discards the entire batch, including any partial prefix reuse.
    pub fn score_request_until(
        &mut self,
        request: &ScoreRequest,
        mut cancelled: impl FnMut() -> bool,
    ) -> Option<ScoreBatch> {
        let mut stopped = false;
        let mut check = || {
            stopped |= cancelled();
            stopped
        };
        let batch = self.score_inner(request, Some(&mut check));
        if check() {
            self.reranker.clear_history();
            None
        } else {
            batch
        }
    }

    fn score_inner(
        &mut self,
        request: &ScoreRequest,
        mut stop: Option<&mut dyn FnMut() -> bool>,
    ) -> Option<ScoreBatch> {
        if stop.as_mut().is_some_and(|f| f()) {
            return None;
        }
        let selected = self.select_within_budget(request);
        let truncated = selected.len() < request.candidates.len();

        let mut scores = Vec::with_capacity(selected.len());
        if self.model_revision == 0 {
            for candidate in &selected {
                scores.push((
                    candidate.id,
                    ModelEvidence::unscored(self.known_ratio(&candidate.text)),
                ));
            }
            return Some(ScoreBatch {
                frame_identity: request.frame_identity,
                model_revision: self.model_revision,
                scores,
                completion_status: CompletionStatus::Unavailable,
            });
        }

        // 隐私输入或未取得左文时按句首评分:不把没确认的正文当作条件。
        let context = if request.context.private {
            ""
        } else {
            request.context.left.text().unwrap_or("")
        };
        let texts: Vec<&str> = selected
            .iter()
            .filter(|candidate| self.encodable(&candidate.text))
            .map(|candidate| candidate.text.as_str())
            .collect();
        let longest = texts
            .iter()
            .map(|text| text.chars().count())
            .max()
            .unwrap_or(0);
        let totals = if texts.is_empty() {
            Vec::new()
        } else {
            if let Some(check) = stop.as_mut() {
                let result = self.reranker.totals_until(context, &texts, Some(*check));
                if check() {
                    return None;
                }
                result
            } else {
                self.reranker.log_probability_totals(context, &texts)
            }
        };

        // 右文:未知侧、已知空串与首字未知都在这里变成 `None`,不会产生任何特征。
        // 私密输入不读右文,与左文一样不把未确认的正文当条件。
        let right_tokens = if request.context.private
            || !request.capabilities.supports_right_context
            || !request.budget.allow_right_context
        {
            None
        } else {
            continuation::right_prefix(
                self.reranker.model(),
                &request.context.right,
                request
                    .budget
                    .max_right_tokens
                    .unwrap_or(DEFAULT_MAX_RIGHT_TOKENS),
            )
        };

        // `texts` 只含可编码候选,按所选顺序排列;逐项对照同一顺序消费。
        let mut totals = totals.into_iter();
        // 右文续写只给预算允许的高竞争候选:请求顺序就是调用方的竞争顺序,取前
        // `max_right_candidates` 条可编码候选。右文结果按所选下标对齐,主体分与
        // 右文分来自同一份左文 KV。
        let mut right_of = vec![None; selected.len()];
        if let Some(right) = right_tokens.as_deref() {
            let max_candidates = request
                .budget
                .max_right_candidates
                .unwrap_or(DEFAULT_MAX_RIGHT_CANDIDATES);
            let picked: Vec<(usize, &str)> = selected
                .iter()
                .enumerate()
                .filter(|(_, candidate)| self.encodable(&candidate.text))
                .take(max_candidates)
                .map(|(index, candidate)| (index, candidate.text.as_str()))
                .collect();
            let batch_size = if stop.is_some() {
                DEFAULT_MAX_RIGHT_CANDIDATES
            } else {
                picked.len().max(1)
            };
            for picked in picked.chunks(batch_size) {
                if stop.as_mut().is_some_and(|f| f()) {
                    return None;
                }
                let picked_texts: Vec<&str> = picked.iter().map(|(_, text)| *text).collect();
                // 与主体评分同一个 `longest`,才能命中同一份左文 KV。
                if let Some(totals) =
                    self.reranker
                        .right_continuation_totals(context, longest, &picked_texts, right)
                {
                    let baseline = totals.baseline_logp_sum;
                    if baseline.is_finite() {
                        for (&(index, _), (sum, tokens)) in picked.iter().zip(&totals.candidates) {
                            if *tokens > 0 && sum.is_finite() {
                                right_of[index] =
                                    Some((f64::from(*sum), f64::from(baseline), *tokens));
                            }
                        }
                    }
                }
            }
        }
        for (index, candidate) in selected.iter().enumerate() {
            let known_ratio = self.known_ratio(&candidate.text);
            let evidence = if self.encodable(&candidate.text) {
                match totals.next() {
                    Some((sum, tokens)) if tokens > 0 && sum.is_finite() => {
                        ModelEvidence::left_context(sum, tokens, known_ratio)
                    }
                    // 模型没有产出可用累计分:显式缺失,绝不用 0.0 伪装。
                    _ => ModelEvidence::unscored(known_ratio),
                }
            } else {
                ModelEvidence::unscored(known_ratio)
            };
            // 右文特征只加在真正得到主体分的候选上:没有左文分就没有「同一份左文
            // KV」可言,宁可不给右文,也不拼出一个半残证据。
            let evidence = match right_of[index] {
                Some((sum, baseline, tokens)) if evidence.is_scored() => {
                    evidence.with_right_continuation(sum, baseline, tokens)
                }
                _ => evidence,
            };
            scores.push((candidate.id, evidence));
        }

        Some(ScoreBatch {
            frame_identity: request.frame_identity,
            model_revision: self.model_revision,
            scores,
            completion_status: if truncated {
                CompletionStatus::PartialBudget
            } else {
                CompletionStatus::Complete
            },
        })
    }

    /// 按顺序装入候选,超出候选数或 Trie 节点预算即截断。
    fn select_within_budget<'a>(&self, request: &'a ScoreRequest) -> Vec<&'a ScoreCandidate> {
        let mut selected: Vec<&ScoreCandidate> = Vec::new();
        let mut prefixes: HashSet<&str> = HashSet::new();
        for candidate in &request.candidates {
            if selected.len() >= request.budget.max_candidates {
                break;
            }
            // 模型读不了的候选不展开任何前缀;它仍要占一个候选位并返回缺失证据。
            if self.encodable(&candidate.text) {
                let cost = trie_cost(&candidate.text, &prefixes);
                if prefixes.len() + cost > request.budget.max_trie_nodes {
                    break;
                }
                trie_add(&candidate.text, &mut prefixes);
            }
            selected.push(candidate);
        }
        selected
    }

    /// 候选是否每个字符都有模型 token。空候选没有可评的主体。
    fn encodable(&self, text: &str) -> bool {
        !text.is_empty()
            && text
                .chars()
                .all(|ch| self.reranker.model().token(ch).is_some())
    }

    /// 模型认识的字占候选总字数的比例;空候选返回 0。
    fn known_ratio(&self, text: &str) -> f32 {
        let mut total = 0u32;
        let mut known = 0u32;
        for ch in text.chars() {
            total += 1;
            if self.reranker.model().token(ch).is_some() {
                known += 1;
            }
        }
        if total == 0 {
            0.0
        } else {
            known as f32 / total as f32
        }
    }
}

/// 一个候选文本会给批量评分新增多少个 Trie 节点(含完整候选)。
///
/// 与 [`crate::bidirectional::BidirectionalScorer`] 共用同一份预算语义。
pub(crate) fn trie_cost<'a>(text: &'a str, seen: &HashSet<&'a str>) -> usize {
    let mut cost = 0;
    for (index, _) in text.char_indices().filter(|(index, _)| *index > 0) {
        if !seen.contains(&text[..index]) {
            cost += 1;
        }
    }
    if !seen.contains(text) {
        cost += 1;
    }
    cost
}

/// 把一个候选的字符前缀记入 Trie 预算。
pub(crate) fn trie_add<'a>(text: &'a str, seen: &mut HashSet<&'a str>) {
    for (index, _) in text.char_indices().filter(|(index, _)| *index > 0) {
        seen.insert(&text[..index]);
    }
    seen.insert(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    use lueying_ranking::{
        Candidate, CandidateId, CandidatePool, ContextMode, FrameIdentity, ModelCapabilities,
        PoolRevision, ScoreBudget, ScoreRequest, SurroundingContext,
    };

    use crate::lm::fixtures::{bits, rerank_model};

    fn request_with(left: &str, candidates: Vec<ScoreCandidate>) -> ScoreRequest {
        ScoreRequest::new(
            FrameIdentity::new(PoolRevision(3), 9, 2, 5),
            SurroundingContext::left_only(left),
            candidates,
        )
    }

    /// 显式声明「模型支持右文」且「本帧允许右文」的请求。
    fn right_request(context: SurroundingContext, candidates: Vec<ScoreCandidate>) -> ScoreRequest {
        let mut request = ScoreRequest::new(
            FrameIdentity::new(PoolRevision(3), 9, 2, 5),
            context,
            candidates,
        );
        request.capabilities = ModelCapabilities {
            supports_right_context: true,
            ..ModelCapabilities::default()
        };
        request.budget = ScoreBudget {
            allow_right_context: true,
            ..ScoreBudget::default()
        };
        request
    }

    fn candidates(texts: &[&str]) -> Vec<ScoreCandidate> {
        texts
            .iter()
            .enumerate()
            .map(|(index, text)| ScoreCandidate::new(CandidateId(index as u32), *text))
            .collect()
    }

    fn pool_for(texts: &[&str]) -> CandidatePool {
        CandidatePool::with_candidates(
            PoolRevision(3),
            texts
                .iter()
                .map(|text| Candidate::new(*text, lueying_ranking::Source::Dictionary)),
        )
    }

    #[test]
    fn ordinary_candidates_match_the_old_per_candidate_reference_bit_for_bit() {
        let model = rerank_model();
        let texts = ["你好", "你吗", "很好", "你很好"];
        let mut scorer = NeuralScorer::new(Arc::clone(&model), 7);
        let batch = scorer.score_request(&request_with("我", candidates(&texts)));
        assert_eq!(batch.completion_status, CompletionStatus::Complete);

        let mut reference = Reranker::new(model);
        let expected = reference.log_probabilities("我", &texts);
        for (index, (_, evidence)) in batch.scores.iter().enumerate() {
            let tokens = evidence.candidate_tokens;
            assert!(tokens > 0, "candidate {index} was not scored");
            // 旧参考值是每字符平均对数概率。用同一 f32 除法从累计和还原,位模式必须
            // 完全相同;不同就说明两边不是按同一顺序累加、也不是同一批运行。
            let mean = evidence.candidate_logp_sum.unwrap() as f32 / tokens as f32;
            assert_eq!(
                mean.to_bits(),
                expected[index].to_bits(),
                "candidate {index} mean log-probability moved"
            );
        }
    }

    #[test]
    fn a_locked_or_trusted_leader_does_not_abort_the_batch() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(model, 7);
        let request = request_with(
            "我",
            vec![
                ScoreCandidate::new(CandidateId(0), "你好")
                    .trusted()
                    .locked(),
                ScoreCandidate::new(CandidateId(1), "你吗"),
                ScoreCandidate::new(CandidateId(2), "很好"),
            ],
        );
        let batch = scorer.score_request(&request);
        for (index, (_, evidence)) in batch.scores.iter().enumerate() {
            assert!(
                evidence.candidate_logp_sum.is_some_and(f64::is_finite),
                "competitor {index} lost its score because the leader was gated"
            );
            assert!(evidence.candidate_tokens > 0);
        }
    }

    #[test]
    fn an_unknown_or_english_leader_still_leaves_the_competitors_scored() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(model, 7);
        let request = request_with(
            "我",
            vec![
                ScoreCandidate::new(CandidateId(0), "bad"),
                ScoreCandidate::new(CandidateId(1), "你好"),
                ScoreCandidate::new(CandidateId(2), "你吗"),
            ],
        );
        let batch = scorer.score_request(&request);
        let leader = batch.scores[0].1;
        assert_eq!(
            leader.candidate_logp_sum, None,
            "unknown text must stay missing"
        );
        assert_eq!(leader.candidate_tokens, 0);
        assert_eq!(leader.known_ratio.to_bits(), 0.0f32.to_bits());
        for (index, &(_, evidence)) in batch.scores.iter().enumerate().skip(1) {
            assert!(
                evidence.candidate_logp_sum.is_some_and(f64::is_finite),
                "competitor {index} was dropped with the unreadable leader"
            );
            assert!(evidence.candidate_tokens > 0);
        }
    }

    #[test]
    fn unknown_characters_report_none_and_the_exact_known_ratio() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(model, 7);
        let batch = scorer.score_request(&request_with(
            "",
            vec![
                ScoreCandidate::new(CandidateId(0), "你x好"),
                ScoreCandidate::new(CandidateId(1), "x"),
                ScoreCandidate::new(CandidateId(2), "bad"),
            ],
        ));
        let expected = [2.0f32 / 3.0, 0.0, 0.0];
        for (index, (_, evidence)) in batch.scores.iter().enumerate() {
            assert_eq!(
                evidence.candidate_logp_sum, None,
                "candidate {index} must not fake a score"
            );
            assert_eq!(evidence.candidate_tokens, 0);
            assert_eq!(
                evidence.known_ratio.to_bits(),
                expected[index].to_bits(),
                "candidate {index} known_ratio"
            );
        }
    }

    #[test]
    fn right_context_fields_stay_empty_for_t08() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(model, 7);
        let batch = scorer.score_request(&request_with("我", candidates(&["你好"])));
        let evidence = batch.scores[0].1;
        assert_eq!(evidence.right_logp_sum, None);
        assert_eq!(evidence.right_baseline_logp_sum, None);
        assert_eq!(evidence.right_tokens, 0);
        assert_eq!(evidence.bidirectional_logit, None);
        assert_eq!(evidence.intent_logits, None);
        assert_eq!(evidence.confidence, None);
    }

    #[test]
    fn right_context_fields_stay_empty_unless_the_frame_asks_for_them() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(Arc::clone(&model), 7);
        // 右文未知:即使模型支持、本帧允许,也没有可续写的正文。
        let batch = scorer.score_request(&right_request(
            SurroundingContext::left_only("我"),
            candidates(&["你好"]),
        ));
        let evidence = batch.scores[0].1;
        assert_eq!(evidence.right_logp_sum, None);
        assert_eq!(evidence.right_baseline_logp_sum, None);
        assert_eq!(evidence.right_tokens, 0);
        assert_eq!(evidence.right_continuation_gain(), None);

        // 右文有效,但模型没声明支持、或本帧不允许、或输入是私密:同样不产生特征。
        let context = SurroundingContext::with_right("我", "吗");
        for case in 0..3 {
            let mut request = right_request(context.clone(), candidates(&["你好"]));
            match case {
                0 => request.capabilities.supports_right_context = false,
                1 => request.budget.allow_right_context = false,
                _ => request.context.private = true,
            }
            let batch = scorer.score_request(&request);
            let evidence = batch.scores[0].1;
            assert_eq!(evidence.right_logp_sum, None, "case {case}");
            assert_eq!(evidence.right_baseline_logp_sum, None, "case {case}");
            assert_eq!(evidence.right_tokens, 0, "case {case}");
        }

        // 双向与意图分项仍然不被填。
        let batch = scorer.score_request(&right_request(
            SurroundingContext::with_right("我", "吗"),
            candidates(&["你好"]),
        ));
        let evidence = batch.scores[0].1;
        assert_eq!(evidence.bidirectional_logit, None);
        assert_eq!(evidence.intent_logits, None);
        assert_eq!(evidence.confidence, None);
    }

    #[test]
    fn both_sides_score_the_same_short_right_prefix_once() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(Arc::clone(&model), 7);
        let texts = ["你好", "很好", "你吗"];
        let request = right_request(
            SurroundingContext::with_right("我", "吗你"),
            candidates(&texts),
        );
        let batch = scorer.score_request(&request);

        // 逐项对照直接调用推理层的同一份计算:接线只能传错 `longest` 或右文
        // token,不能多算出第二份基线。
        let mut reference = Reranker::new(Arc::clone(&model));
        let right: Vec<u32> = "吗你"
            .chars()
            .map(|ch| model.token(ch).expect("fixture knows it"))
            .collect();
        let expected = reference
            .right_continuation_totals("我", 2, &texts, &right)
            .expect("two right characters fit");
        assert_eq!(expected.tokens, 2);
        for (index, (_, evidence)) in batch.scores.iter().enumerate() {
            assert_eq!(evidence.right_tokens, 2, "candidate {index}");
            assert_eq!(
                evidence.right_logp_sum.map(f64::to_bits),
                Some(f64::from(expected.candidates[index].0).to_bits()),
                "candidate {index} right continuation"
            );
            assert_eq!(
                evidence.right_baseline_logp_sum.map(f64::to_bits),
                Some(f64::from(expected.baseline_logp_sum).to_bits()),
                "candidate {index} right baseline"
            );
            assert!(
                evidence
                    .right_continuation_gain()
                    .is_some_and(|gain| (-4.0..=4.0).contains(&gain)),
                "candidate {index} gain must be clamped"
            );
        }
    }

    #[test]
    fn a_right_only_context_still_scores_the_continuation() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(model, 7);
        // RightOnly:左文确认为空,右文有正文。
        let context = SurroundingContext::with_right("", "你吗");
        assert_eq!(context.mode(), ContextMode::RightOnly);
        let batch = scorer.score_request(&right_request(context, candidates(&["很好"])));
        let evidence = batch.scores[0].1;
        assert!(evidence.candidate_logp_sum.is_some());
        assert_eq!(evidence.right_tokens, 2);
        assert!(evidence.right_logp_sum.is_some_and(f64::is_finite));
        assert!(evidence.right_baseline_logp_sum.is_some_and(f64::is_finite));
    }

    #[test]
    fn a_known_empty_right_side_adds_no_feature() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(model, 7);
        let context = SurroundingContext::with_right("我", "");
        assert!(context.right.is_known_empty());
        let batch = scorer.score_request(&right_request(context, candidates(&["你好"])));
        let evidence = batch.scores[0].1;
        assert_eq!(evidence.right_logp_sum, None);
        assert_eq!(evidence.right_baseline_logp_sum, None);
        assert_eq!(evidence.right_tokens, 0);
    }

    #[test]
    fn an_unknown_right_character_cancels_or_truncates_the_side() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(Arc::clone(&model), 7);
        // 首字未知:取消整侧。
        let batch = scorer.score_request(&right_request(
            SurroundingContext::with_right("我", "x吗"),
            candidates(&["你好"]),
        ));
        let evidence = batch.scores[0].1;
        assert_eq!(evidence.right_logp_sum, None);
        assert_eq!(evidence.right_tokens, 0);

        // 中途未知:截断到已知前缀,`right_tokens` 是截断后的真实 token 数。
        let batch = scorer.score_request(&right_request(
            SurroundingContext::with_right("我", "吗x你"),
            candidates(&["你好"]),
        ));
        let truncated = batch.scores[0].1;
        assert_eq!(truncated.right_tokens, 1);

        let mut reference = Reranker::new(Arc::clone(&model));
        let right = vec![model.token('吗').expect("fixture knows it")];
        let expected = reference
            .right_continuation_totals("我", 2, &["你好"], &right)
            .expect("one right character fits");
        assert_eq!(
            truncated.right_logp_sum.map(f64::to_bits),
            Some(f64::from(expected.candidates[0].0).to_bits())
        );
        assert_eq!(
            truncated.right_baseline_logp_sum.map(f64::to_bits),
            Some(f64::from(expected.baseline_logp_sum).to_bits())
        );
    }

    #[test]
    fn the_right_budget_caps_candidates_and_tokens() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(model, 7);
        let mut request = right_request(
            SurroundingContext::with_right("我", "你吗"),
            candidates(&["你好", "很好"]),
        );
        request.budget.max_right_candidates = Some(1);
        let batch = scorer.score_request(&request);
        assert!(batch.scores[0].1.right_logp_sum.is_some());
        assert_eq!(
            batch.scores[1].1.right_logp_sum, None,
            "only the leader was picked"
        );
        assert_eq!(batch.scores[1].1.right_tokens, 0);

        let mut request = right_request(
            SurroundingContext::with_right("我", "你吗"),
            candidates(&["你好"]),
        );
        request.budget.max_right_tokens = Some(1);
        let batch = scorer.score_request(&request);
        assert_eq!(batch.scores[0].1.right_tokens, 1);

        // 明确给 0 就是不续写,而不是「取默认值」。
        let mut request = right_request(
            SurroundingContext::with_right("我", "你吗"),
            candidates(&["你好"]),
        );
        request.budget.max_right_tokens = Some(0);
        let batch = scorer.score_request(&request);
        assert_eq!(batch.scores[0].1.right_logp_sum, None);
        assert_eq!(batch.scores[0].1.right_tokens, 0);
    }

    #[test]
    fn the_right_branch_never_pollutes_the_next_keys_prefix() {
        let model = rerank_model();
        let mut used = NeuralScorer::new(Arc::clone(&model), 7);
        // 第一键:(左文, 右文) 真的跑了右文分支。
        let first = right_request(
            SurroundingContext::with_right("我", "吗"),
            candidates(&["你好", "很好"]),
        );
        let scored = used.score_request(&first);
        assert!(
            scored
                .scores
                .iter()
                .all(|(_, evidence)| evidence.right_tokens == 1),
            "the right branch must have run for this test to mean anything"
        );
        // 右文不得写回前缀:缓存仍然只是左文的 token。
        let (cached, _) = used.reranker.cached.as_ref().expect("prefix was scored");
        assert_eq!(cached, &model.prefix_tokens("我", 2));

        // 下一键:左文变长、右文未知。与一个从未跑过右文的评分服务相比,
        // 结果和左前缀 KV 都必须逐比特相同。
        let next = request_with("我们", candidates(&["你好", "很好", "你吗"]));
        let after = used.score_request(&next);
        let mut fresh = NeuralScorer::new(Arc::clone(&model), 7);
        let clean = fresh.score_request(&next);
        assert_bitwise_equal(&after, &clean);
        assert_prefix_bitwise_equal(&used.reranker, &fresh.reranker);
    }

    #[test]
    fn a_right_scored_batch_passes_the_strict_ranking_validation() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(model, 7);
        let texts = ["你好", "很好"];
        let request = right_request(
            SurroundingContext::with_right("我", "吗"),
            vec![
                ScoreCandidate::new(CandidateId(0), texts[0]),
                ScoreCandidate::new(CandidateId(1), texts[1]).locked(),
            ],
        );
        let pool = pool_for(&texts);
        let batch = scorer.score_request(&request);
        assert!(
            batch
                .scores
                .iter()
                .any(|(_, evidence)| evidence.right_tokens > 0)
        );
        assert_eq!(batch.validate(&request.frame_identity, &pool), Ok(()));
    }

    fn assert_bitwise_equal(actual: &ScoreBatch, expected: &ScoreBatch) {
        assert_eq!(actual.frame_identity, expected.frame_identity);
        assert_eq!(actual.model_revision, expected.model_revision);
        assert_eq!(actual.completion_status, expected.completion_status);
        assert_eq!(actual.scores.len(), expected.scores.len());
        let bits = |value: Option<f64>| value.map(f64::to_bits);
        for ((left_id, left), (right_id, right)) in actual.scores.iter().zip(&expected.scores) {
            assert_eq!(left_id, right_id);
            assert_eq!(
                bits(left.candidate_logp_sum),
                bits(right.candidate_logp_sum),
                "{left_id:?} candidate_logp_sum"
            );
            assert_eq!(left.candidate_tokens, right.candidate_tokens, "{left_id:?}");
            assert_eq!(
                bits(left.right_logp_sum),
                bits(right.right_logp_sum),
                "{left_id:?}"
            );
            assert_eq!(
                bits(left.right_baseline_logp_sum),
                bits(right.right_baseline_logp_sum),
                "{left_id:?}"
            );
            assert_eq!(left.right_tokens, right.right_tokens, "{left_id:?}");
            assert_eq!(
                left.known_ratio.to_bits(),
                right.known_ratio.to_bits(),
                "{left_id:?}"
            );
        }
    }

    fn assert_prefix_bitwise_equal(actual: &Reranker, expected: &Reranker) {
        let (actual_tokens, actual_prefix) = actual.cached.as_ref().expect("prefix was scored");
        let (expected_tokens, expected_prefix) =
            expected.cached.as_ref().expect("prefix was scored");
        assert_eq!(actual_tokens, expected_tokens, "cached prefix tokens moved");
        assert_eq!(actual_prefix.length, expected_prefix.length);
        for (left, right) in actual_prefix.keys.iter().zip(expected_prefix.keys.iter()) {
            assert_eq!(bits(left), bits(right), "cached prefix keys moved");
        }
        for (left, right) in actual_prefix
            .values
            .iter()
            .zip(expected_prefix.values.iter())
        {
            assert_eq!(bits(left), bits(right), "cached prefix values moved");
        }
        assert_eq!(
            bits(&actual_prefix.last_hidden.values),
            bits(&expected_prefix.last_hidden.values),
            "cached prefix last hidden moved"
        );
    }

    #[test]
    fn the_candidate_budget_truncates_in_order() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(model, 7);
        let mut request = request_with("我", candidates(&["你好", "你吗", "很好"]));
        request.budget = ScoreBudget {
            max_candidates: 2,
            ..ScoreBudget::default()
        };
        let batch = scorer.score_request(&request);
        assert_eq!(batch.scores.len(), 2);
        assert_eq!(batch.scores[0].0, CandidateId(0));
        assert_eq!(batch.scores[1].0, CandidateId(1));
        assert_eq!(batch.completion_status, CompletionStatus::PartialBudget);
    }

    #[test]
    fn the_trie_budget_truncates_in_order() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(model, 7);
        let mut request = request_with("我", candidates(&["你好", "你吗"]));
        // 「你好」需要「你」「你好」两个节点;「你吗」只剩一个节点位置。
        request.budget = ScoreBudget {
            max_trie_nodes: 2,
            ..ScoreBudget::default()
        };
        let batch = scorer.score_request(&request);
        assert_eq!(batch.scores.len(), 1);
        assert_eq!(batch.scores[0].0, CandidateId(0));
        assert_eq!(batch.completion_status, CompletionStatus::PartialBudget);
    }

    #[test]
    fn the_batch_passes_the_strict_ranking_validation() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(model, 7);
        let texts = ["bad", "你好", "你吗"];
        let request = request_with(
            "我",
            vec![
                ScoreCandidate::new(CandidateId(0), texts[0]),
                ScoreCandidate::new(CandidateId(1), texts[1]).trusted(),
                ScoreCandidate::new(CandidateId(2), texts[2]).locked(),
            ],
        );
        let pool = pool_for(&texts);
        let batch = scorer.score_request(&request);
        assert_eq!(
            batch.validate(&request.frame_identity, &pool),
            Ok(()),
            "scorer must return ids, finite values and revisions the pool accepts"
        );
    }

    #[test]
    fn a_zero_model_revision_is_reported_as_unavailable_not_scored() {
        let model = rerank_model();
        let mut scorer = NeuralScorer::new(model, 0);
        let request = request_with("我", candidates(&["你好", "bad"]));
        let batch = scorer.score_request(&request);
        assert_eq!(batch.model_revision, 0);
        assert_eq!(batch.completion_status, CompletionStatus::Unavailable);
        for (_, evidence) in &batch.scores {
            assert_eq!(evidence.candidate_logp_sum, None);
            assert!(!evidence.has_model_outputs());
        }
    }

    #[test]
    fn interrupted_batches_are_atomic_and_recover_bitwise() {
        use crate::lm::fixtures::{Spec, model};
        let model = Arc::new(model(&Spec::indexed(8, 2, 2, 32)));
        let texts: Vec<_> = (0..64)
            .map(|i| {
                (0..6)
                    .map(|j| if i & (1 << j) == 0 { '你' } else { '好' })
                    .collect::<String>()
            })
            .collect();
        let mut req = right_request(
            SurroundingContext::with_right("我", "吗你"),
            candidates(&texts.iter().map(String::as_str).collect::<Vec<_>>()),
        );
        req.budget.max_right_candidates = Some(20);
        req.budget.max_candidates = 64;
        req.budget.max_trie_nodes = 512;
        let expected = NeuralScorer::new(model.clone(), 7).score_request(&req);
        assert_eq!(
            expected
                .scores
                .iter()
                .filter(|(_, e)| e.right_tokens > 0)
                .count(),
            20
        );
        let mut checks = 0;
        let actual = NeuralScorer::new(model.clone(), 7)
            .score_request_until(&req, || {
                checks += 1;
                false
            })
            .unwrap();
        assert_bitwise_equal(&actual, &expected);
        assert!(checks >= 6);
        for at in 1..=checks {
            let mut scorer = NeuralScorer::new(model.clone(), 7);
            let mut n = 0;
            assert!(
                scorer
                    .score_request_until(&req, || {
                        n += 1;
                        n == at
                    })
                    .is_none()
            );
            assert_bitwise_equal(&scorer.score_request(&req), &expected);
        }

        let mut hot = NeuralScorer::new(model.clone(), 7);
        for (left, right, limit) in [
            ("我", "你", 32),
            ("我好", "", 20),
            ("我", "好", 12),
            ("你", "吗", 32),
            ("你", "我", 64),
        ] {
            req.context = SurroundingContext::with_right(left, right);
            req.budget.max_candidates = limit;
            req.budget.allow_right_context = limit >= 32;
            req.candidates.rotate_left(3);
            let actual = hot.score_request_until(&req, || false).unwrap();
            let cold = NeuralScorer::new(model.clone(), 7).score_request(&req);
            assert_bitwise_equal(&actual, &cold);
        }
    }
}
