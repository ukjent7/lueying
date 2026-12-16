//! 个人证据批量装配:把旧解码器的分项与只读记忆索引装配成结构化证据。
//!
//! 规格 5.4 / 7.4 T13。三个来源各自只回答自己知道的事实:
//!
//! 1. [`Candidate`] 上的 `personal` 仍是排序分里的个人加分总额。解码器在写入
//!    它的同一处逐项记下 [`PersonalSplit`](子词、词序、原串、近期选择),装配器
//!    只翻译,不重新计算,也不改动 `Candidate::score`。
//! 2. 旧 [`UserDict`](crate::UserDict) 只提供真实使用次数与英文确认。旧档案没有
//!    显式整句确认事件,因此 `whole_confirmations` 恒为 0;子词加分绝不被伪装成
//!    整句确认。
//! 3. 只读 [`MemoryIndex`](lueying_memory::index::MemoryIndex) 只在
//!    `view.expose_new_memory() && view.access().can_expose` 时读取。`index_memory_gain`
//!    不进入有效个人总分;整句确认只作为证据字段供 T14 影子评测读取。生产开关
//!    默认关闭(`can_expose_new_memory=false`),关闭时所有索引字段保持 0,候选、
//!    顺序、分数与上屏语义与基线逐位一致。
//!
//! 关闭新记忆(默认)时,`attach` 只做每候选两次哈希查询:不读索引、不构造键串、
//! 不分配字符串,装配出的分量与旧总分逐位相等。
//!
//! 互斥契约由 [`lueying_ranking::PersonalEvidence::effective_personal_total`]
//! 统一执行:结构化装配时不再叠加 `legacy_gain`;`domain_gain` 是
//! `index_memory_gain` 的子集,绝不重复计入。

use lueying_ranking::{CandidateId, CandidatePool, LongTermMemoryRollout, PersonalEvidence};

use crate::Engine;
use crate::lexicon::{cache_gain, user_gain};
use crate::memory_view::MemoryView;
use crate::query::Candidate;
use crate::user::UserDict;

/// 一次重算的个人证据查询上下文。
///
/// `keystrokes` 是用户实际敲的串(可含隔音符),`query` 是方案展开后的规范串;
/// 双拼下两者不同,原串记忆两个键都要查。`previous` 是上一上屏词,用于词序证据。
#[derive(Clone, Copy)]
pub struct PersonalQuery<'a> {
    pub keystrokes: &'a str,
    pub query: &'a str,
    pub previous: Option<&'a str>,
}

/// 旧候选上已经拆开的个人加分。
///
/// 解码器每写一笔 `personal` 就同时写对应分量;四项按
/// `word → transition → raw → recent` 的累加顺序求和,与旧 `personal` 逐位相等。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PersonalSplit {
    /// 已学习子词/整词的饱和加分。
    pub(crate) word: f64,
    /// 个人词序习惯的加分。
    pub(crate) transition: f64,
    /// 原样输入记忆的加分。
    pub(crate) raw: f64,
    /// 近期选择槽位带来的加分。
    pub(crate) recent: f64,
}

impl PersonalSplit {
    /// 按解码器的累加顺序求和;不要改成别的顺序,否则会差最后一位。
    pub(crate) fn total(&self) -> f64 {
        self.word + self.transition + self.raw + self.recent
    }

    /// 拆分是否覆盖了整笔旧总分(逐位比较)。
    pub(crate) fn is_complete_for(&self, personal: f64) -> bool {
        self.total().to_bits() == personal.to_bits()
    }
}

/// 把一批候选的个人证据装配到 [`Candidate::personal_evidence`]。
///
/// 幂等:同一批候选重复装配得到相同结果。调用方在召回完成后、建立候选池之前
/// 调用一次;私密/未知状态直接写全零证据,不读旧词库,也不读新索引。
pub fn attach(cands: &mut [Candidate], view: &MemoryView, query: &PersonalQuery<'_>) {
    // 无权暴露个人数据:所有个人分量归零,连使用次数与置顶标记都不保留。
    if !view.access().can_expose {
        for cand in cands.iter_mut() {
            cand.personal_evidence = Some(PersonalEvidence::default());
        }
        return;
    }
    let user_shared = view.legacy_user();
    let user = user_shared
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now_secs = crate::user::now();
    let correction_half_life = user.correction_half_life();
    // 新索引只在两道门都打开时读取;关闭时不构造任何临时键串。
    let index = view.new_memory_enabled().then(|| IndexKeys::new(query));
    for cand in cands.iter_mut() {
        let mut evidence = legacy_evidence(cand);
        attach_legacy_dict(&mut evidence, cand, &user);
        if let Some(keys) = index.as_ref() {
            attach_index(
                &mut evidence,
                cand,
                view,
                keys,
                query.previous,
                now_secs,
                correction_half_life,
            );
        }
        cand.personal_evidence = Some(evidence);
    }
}

impl Engine {
    /// 设置长期记忆分级开关。默认全关,关闭时任何候选分数与顺序不变。
    ///
    /// 收益只在两道门都打开时生效：`expose_new_memory` 与
    /// `access.can_expose`;私密/`Unknown`/禁读下证据本身已被清零,收益恒为 0。
    pub fn set_long_term_rollout(&mut self, rollout: LongTermMemoryRollout) {
        self.long_term_rollout = rollout;
        self.cfg.long_term_rollout = rollout;
    }

    /// 当前长期记忆分级开关。
    pub fn long_term_rollout(&self) -> LongTermMemoryRollout {
        self.long_term_rollout
    }
}

/// 确定性发布路径上的分级长期收益。
///
/// 只在分级开关打开、新索引允许读取且确实有正收益时返回评分批次；否则
/// 返回 `None`,调用方继续走无模型路径,保证默认关闭时逐比特不变。模型路径
/// 由融合层自己处理长期证据,这里不叠加,避免同一收益被算两次。
pub(crate) fn long_term_scores(
    engine: &Engine,
    pool: &CandidatePool,
    base_scores: &[(CandidateId, f64)],
) -> Option<Vec<(CandidateId, f64)>> {
    let rollout = engine.long_term_rollout;
    if !rollout.is_enabled() || !engine.access.can_expose || !engine.expose_new_memory {
        return None;
    }
    let mut changed = false;
    let mut scores = Vec::with_capacity(pool.len());
    for candidate in pool.iter() {
        let gain = rollout.gain(&candidate.personal);
        if gain > 0.0 {
            changed = true;
        }
        let base = base_scores
            .get(candidate.id.index())
            .map(|&(_, score)| score)
            .unwrap_or(candidate.legacy_score);
        scores.push((candidate.id, base + gain));
    }
    // 发布器按传入顺序处理 `Some(scores)`；这里必须按与 `order_ranked`
    // 相同的「发布位置优先 → 分数降序 → 候选 ID」排好，不能退回池原序。
    scores.sort_by(|(left_id, left_score), (right_id, right_score)| {
        let left_priority = pool
            .get(*left_id)
            .map_or(u8::MAX, |candidate| candidate.placement.priority());
        let right_priority = pool
            .get(*right_id)
            .map_or(u8::MAX, |candidate| candidate.placement.priority());
        left_priority
            .cmp(&right_priority)
            .then_with(|| right_score.total_cmp(left_score))
            .then_with(|| left_id.cmp(right_id))
    });
    changed.then_some(scores)
}

/// 只按候选自身与拆分记录装配证据。适配层在没有批量证据时也走这里。
pub(crate) fn legacy_evidence(cand: &Candidate) -> PersonalEvidence {
    let mut evidence = PersonalEvidence {
        whole_level: cand.level,
        recent_pick: cand.recent_pick,
        explicit_rejection: if cand.rejected { 1.0 } else { 0.0 },
        pinned: cand.pinned,
        fuzzy_relief: cand.relief,
        ..PersonalEvidence::default()
    };
    if cand.personal_split.is_complete_for(cand.personal) {
        // 结构化:分量是权威值,legacy_gain 保持 0。
        evidence.structured_assembled = true;
        evidence.component_gain = cand.personal_split.word;
        evidence.transition_gain = cand.personal_split.transition;
        evidence.raw_memory_gain = cand.personal_split.raw;
        evidence.recent_pick_gain = cand.personal_split.recent;
    } else {
        // 没有拆分记录的旧候选(测试、旧适配、手工构造):整体进 legacy_gain,
        // 分量全 0,绝不两边都写。
        evidence.structured_assembled = false;
        evidence.legacy_gain = cand.personal;
    }
    evidence
}

/// 旧 `UserDict` 能证明的事实:真实使用次数与英文确认。
///
/// 旧档案没有显式整句确认事件,`whole_confirmations` 保持 0;普通学习路径的
/// 子词加分已经落在 `component_gain`,不再往整句确认上借。
fn attach_legacy_dict(evidence: &mut PersonalEvidence, cand: &Candidate, user: &UserDict) {
    let Some(key) = cand.learn_key.as_deref() else {
        return;
    };
    evidence.whole_uses = user.entry_uses(key, cand.learning_text());
    if cand.verbatim_english
        && let Some(entry) = user.english_entry(key)
    {
        // 与英文模块同一个换算,不另造权重;只做证据,不进入有效总分。
        evidence.english_confirmation_gain = crate::features::english::memory_gain(entry);
    }
}

/// 只读记忆索引的影子证据。
///
/// 全局与分域由 [`MemoryView`] 去重融合;`domain_gain` 只记录分域独有的补充
/// 部分(两侧都出现时融合值是最大值,已含在 `index_memory_gain` 里),因此
/// 永远不会被算第二次。整句确认只数显式确认事件,不读子词使用次数。
fn attach_index(
    evidence: &mut PersonalEvidence,
    cand: &Candidate,
    view: &MemoryView,
    keys: &IndexKeys,
    previous: Option<&str>,
    now_secs: u64,
    correction_half_life: f64,
) {
    let text = cand.learning_text();
    let mut word_gain = 0.0f64;
    if let Some(key) = cand.learn_key.as_deref() {
        // 词证据:同一个学习键下与候选词面一致的融合词条。
        for entry in view.query_words(key, now_secs, correction_half_life) {
            if entry.word != text || !entry.gain.is_finite() || entry.gain <= 0.0 {
                continue;
            }
            let gain = user_gain(entry.gain);
            word_gain += gain;
            if entry.in_domain && !entry.in_global {
                evidence.domain_gain += gain;
            }
        }
        // 显式整句确认:只有真实确认事件才计数,取全局/分域的最大值。
        for entry in view.query_whole(key) {
            if entry.text == text {
                evidence.whole_confirmations =
                    evidence.whole_confirmations.max(entry.confirmations);
            }
        }
    }
    // 原串记忆:击键串与展开串都能命中同一个词面。
    for raw in std::iter::once(keys.raw.as_str()).chain(keys.expanded.as_deref()) {
        for entry in view.query_raw(raw, now_secs) {
            if entry.word != text || !entry.gain.is_finite() || entry.gain <= 0.0 {
                continue;
            }
            let gain = cache_gain(entry.gain);
            word_gain += gain;
            if entry.in_domain && !entry.in_global {
                evidence.domain_gain += gain;
            }
        }
    }
    // 词序证据:只看多字词,与原词序加分同一口径;整条路径仍受同一上限约束。
    let mut transition = 0.0f64;
    let mut prev = previous;
    for word in &cand.words {
        if word.is_empty() {
            prev = None;
            continue;
        }
        if let Some(left) = prev.filter(|left| multi_char(left) && multi_char(word))
            && let Some(entry) = view
                .query_next(left, now_secs)
                .into_iter()
                .find(|entry| entry.next == word && entry.gain > 0.0)
        {
            let gain = crate::user::transition_step_gain(entry.gain);
            transition += gain;
            if entry.in_domain && !entry.in_global {
                evidence.domain_gain += gain;
            }
        }
        prev = Some(word.as_str());
    }
    let transition = transition.min(crate::user::TRANSITION_BONUS_MAX);
    // T17 分级启用读取分开的阶段字段;聚合值只作为影子证据,T14/T15 不重复相加。
    evidence.long_term_word_gain = word_gain;
    evidence.long_term_transition_gain = transition;
    evidence.index_memory_gain = word_gain + transition;
    // 分域补充同样是子集:上限截断后不能超过总量。
    evidence.domain_gain = evidence.domain_gain.min(evidence.index_memory_gain);
}

/// 索引查询要用的临时键串;只在开关打开时构造一次。
struct IndexKeys {
    raw: String,
    expanded: Option<String>,
}

impl IndexKeys {
    fn new(query: &PersonalQuery<'_>) -> Self {
        let raw = query.keystrokes.replace('\'', "");
        let expanded = (query.query != query.keystrokes).then(|| query.query.replace('\'', ""));
        Self { raw, expanded }
    }
}

fn multi_char(word: &str) -> bool {
    word.chars().nth(1).is_some()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lueying_dict::Dictionary;
    use lueying_memory::event::{MemoryRevision, MemoryScope, ScopeId};
    use lueying_memory::index::{
        MemoryIndexBuilder, RawMemory, SourceFingerprint, TransitionMemory, WholeConfirmation,
        WordMemory,
    };

    use super::*;
    use crate::{Config, Engine, Key, PrivacyState, UserDict};

    const NOW: u64 = 1_800_000_000;
    const WORDS: &str = "\
你\t100000\tni
尼\t40000\tni
妮\t30000\tni
好\t100000\thao
";

    fn engine() -> Engine {
        let (dict, bad) = Dictionary::from_text(WORDS);
        assert_eq!(bad, 0);
        crate::user::set_sim_now(NOW);
        Engine::new(Arc::new(dict), Config::default())
    }

    fn query<'a>(
        keystrokes: &'a str,
        query: &'a str,
        previous: Option<&'a str>,
    ) -> PersonalQuery<'a> {
        PersonalQuery {
            keystrokes,
            query,
            previous,
        }
    }

    fn user_of(engine: &Engine) -> std::sync::RwLockWriteGuard<'_, UserDict> {
        engine
            .user
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn global_index() -> Arc<lueying_memory::index::MemoryIndex> {
        let mut builder = MemoryIndexBuilder::new(MemoryRevision(11), MemoryScope::Global);
        builder
            .push_word(
                "ni",
                WordMemory::new("你", 4, 2.0, NOW).with_source(SourceFingerprint(1)),
            )
            .push_word("ni", WordMemory::new("妮", 2, 2.0, NOW))
            .push_raw("ni", RawMemory::new("你", 3, 2.0, NOW))
            .push_transition("你", TransitionMemory::new("好", 3, 2.0, NOW))
            .push_whole("ni", WholeConfirmation::new("你", 2, NOW));
        Arc::new(builder.build())
    }

    fn domain_index() -> Arc<lueying_memory::index::MemoryIndex> {
        let mut builder =
            MemoryIndexBuilder::new(MemoryRevision(12), MemoryScope::Domain(ScopeId(7)));
        builder
            .push_word(
                "ni",
                WordMemory::new("你", 6, 2.0, NOW).with_source(SourceFingerprint(2)),
            )
            .push_raw("ni", RawMemory::new("你", 5, 2.0, NOW))
            .push_transition("你", TransitionMemory::new("好", 4, 2.0, NOW))
            .push_whole("ni", WholeConfirmation::new("你", 3, NOW));
        Arc::new(builder.build())
    }

    fn domain_only_index() -> Arc<lueying_memory::index::MemoryIndex> {
        let mut builder =
            MemoryIndexBuilder::new(MemoryRevision(13), MemoryScope::Domain(ScopeId(9)));
        builder.push_word("hao", WordMemory::new("好", 5, 2.0, NOW));
        Arc::new(builder.build())
    }

    fn expose(engine: &mut Engine, global: Arc<lueying_memory::index::MemoryIndex>) {
        engine.set_memory_snapshots(Some(global), Some(domain_index()), MemoryRevision(21));
        engine.set_expose_new_memory(true);
    }

    /// 生产重算路径上的候选必须全部是结构化装配:分量是权威值,
    /// `legacy_gain` 恒为 0。旧适配层只用于回放/基准,不得漏进生产融合。
    #[test]
    fn production_recompute_never_falls_back_to_legacy_gain() {
        for raw in ["ni", "hao", "nihaoma", "jintiantianqihenbucuo"] {
            let mut engine = engine();
            type_in(&mut engine, raw);
            let pool = engine.candidate_pool();
            assert!(!pool.is_empty(), "{raw}: 输入应有候选");
            for candidate in pool.iter() {
                assert!(
                    candidate.personal.structured_assembled,
                    "{raw}: {} 没有结构化装配",
                    candidate.text
                );
                assert_eq!(
                    candidate.personal.legacy_gain.to_bits(),
                    0f64.to_bits(),
                    "{raw}: {} 仍在末尾叠加 legacy_gain",
                    candidate.text
                );
            }
        }
    }

    #[test]
    fn split_components_are_attributed_and_sum_to_the_old_total() {
        let engine = engine();
        let mut cand = Candidate::whole(2, "你", 1.0);
        cand.learn_key = Some("ni".to_string());
        cand.level = 0.75;
        cand.personal = 1.5;
        cand.personal_split.word = 0.5;
        cand.personal_split.transition = 0.375;
        cand.personal_split.raw = 0.625;
        let expected = cand.personal;
        let mut cands = [cand];

        attach(&mut cands, &engine.memory_view(), &query("ni", "ni", None));
        let evidence = cands[0].personal_evidence.expect("evidence");

        assert!(evidence.structured_assembled);
        assert_eq!(evidence.component_gain.to_bits(), 0.5f64.to_bits());
        assert_eq!(evidence.transition_gain.to_bits(), 0.375f64.to_bits());
        assert_eq!(evidence.raw_memory_gain.to_bits(), 0.625f64.to_bits());
        assert_eq!(evidence.recent_pick_gain.to_bits(), 0.0f64.to_bits());
        assert_eq!(evidence.legacy_gain.to_bits(), 0f64.to_bits());
        assert_eq!(evidence.whole_level.to_bits(), 0.75f64.to_bits());
        // 互斥契约:新旧两边绝不叠加,总分与旧 `personal` 逐位一致。
        assert_eq!(
            evidence.effective_personal_total().to_bits(),
            expected.to_bits()
        );
        assert!(!evidence.has_whole_confirmation());
    }

    #[test]
    fn candidates_without_a_split_keep_their_total_in_legacy_gain() {
        let engine = engine();
        let mut cand = Candidate::whole(2, "你", 1.0);
        cand.personal = 2.0;
        let expected = cand.personal;
        let mut cands = [cand];

        attach(&mut cands, &engine.memory_view(), &query("ni", "ni", None));
        let evidence = cands[0].personal_evidence.expect("evidence");

        assert!(!evidence.structured_assembled);
        assert_eq!(evidence.legacy_gain.to_bits(), expected.to_bits());
        for component in [
            evidence.component_gain,
            evidence.transition_gain,
            evidence.raw_memory_gain,
            evidence.recent_pick_gain,
        ] {
            assert_eq!(component.to_bits(), 0f64.to_bits());
        }
        assert_eq!(
            evidence.effective_personal_total().to_bits(),
            expected.to_bits()
        );
    }

    #[test]
    fn recent_pick_slot_is_its_own_component() {
        let engine = engine();
        let mut cand = Candidate::whole(2, "你", 1.0);
        cand.personal = 0.75;
        cand.personal_split.recent = 0.75;
        cand.recent_pick = true;
        let mut cands = [cand];

        attach(&mut cands, &engine.memory_view(), &query("ni", "ni", None));
        let evidence = cands[0].personal_evidence.expect("evidence");
        assert!(evidence.recent_pick);
        assert_eq!(evidence.recent_pick_gain.to_bits(), 0.75f64.to_bits());
        assert_eq!(evidence.component_gain.to_bits(), 0f64.to_bits());
        assert_eq!(
            evidence.effective_personal_total().to_bits(),
            0.75f64.to_bits()
        );
    }

    #[test]
    fn old_user_dict_provides_uses_but_never_whole_confirmations() {
        let engine = engine();
        {
            let mut user = user_of(&engine);
            user.learn("ni", "你");
            user.learn("ni", "你");
            // 整句按读音学习也只是普通词条,不是显式整句确认事件。
            user.learn("ni'hao", "你好");
        }
        let mut word = Candidate::whole(2, "你", 1.0);
        word.learn_key = Some("ni".to_string());
        word.learned = true;
        word.personal = 1.0;
        word.personal_split.word = 1.0;
        let mut sentence = Candidate::whole(4, "你好", 1.0);
        sentence.learn_key = Some("ni'hao".to_string());
        sentence.learned = true;
        sentence.personal = 1.0;
        sentence.personal_split.word = 1.0;
        let mut cands = [word, sentence];

        attach(&mut cands, &engine.memory_view(), &query("ni", "ni", None));

        let word = cands[0].personal_evidence.expect("word evidence");
        assert_eq!(word.whole_uses, 2);
        assert_eq!(word.whole_confirmations, 0);
        assert!(!word.has_whole_confirmation());
        let sentence = cands[1].personal_evidence.expect("sentence evidence");
        assert_eq!(sentence.whole_uses, 1);
        assert_eq!(
            sentence.whole_confirmations, 0,
            "旧档案没有显式整句确认,子词学习不能借给它"
        );
        assert!(!sentence.has_whole_confirmation());
    }

    #[test]
    fn english_confirmation_is_evidence_only() {
        let engine = engine();
        user_of(&engine).learn_english("Bad");
        let mut cand = Candidate::whole(3, "bad", 1.0);
        cand.verbatim_english = true;
        cand.learn_key = Some("bad".to_string());
        let mut cands = [cand];

        attach(&mut cands, &engine.memory_view(), &query("ba", "ba", None));
        let evidence = cands[0].personal_evidence.expect("evidence");
        assert!(evidence.english_confirmation_gain > 0.0);
        assert_eq!(evidence.mixed_confirmation_gain.to_bits(), 0f64.to_bits());
        assert_eq!(evidence.constructed_phrase_gain.to_bits(), 0f64.to_bits());
        // 证据只在英文模块自己的分数里,不能再次进入个人总分。
        assert_eq!(
            evidence.effective_personal_total().to_bits(),
            0f64.to_bits()
        );
        assert!(!evidence.has_whole_confirmation());
    }

    #[test]
    fn rejection_is_its_own_signal() {
        let engine = engine();
        let mut cand = Candidate::whole(2, "你", 1.0);
        cand.rejected = true;
        let mut cands = [cand];

        attach(&mut cands, &engine.memory_view(), &query("ni", "ni", None));
        let evidence = cands[0].personal_evidence.expect("evidence");
        assert!(evidence.is_rejected());
        assert_eq!(evidence.explicit_rejection.to_bits(), 1.0f32.to_bits());
        assert!(!evidence.has_whole_confirmation());
        assert_eq!(
            evidence.effective_personal_total().to_bits(),
            0f64.to_bits()
        );
    }

    #[test]
    fn private_and_unknown_states_zero_every_personal_field() {
        for privacy in [PrivacyState::Private, PrivacyState::Unknown] {
            let mut engine = engine();
            user_of(&engine).learn("ni", "你");
            engine.set_privacy_mode(privacy);
            let mut cand = Candidate::whole(2, "你", 1.0);
            cand.learn_key = Some("ni".to_string());
            cand.level = 1.0;
            cand.personal = 3.0;
            cand.personal_split.word = 3.0;
            cand.rejected = true;
            cand.pinned = true;
            cand.recent_pick = true;
            cand.relief = 0.5;
            let mut cands = [cand];

            attach(&mut cands, &engine.memory_view(), &query("ni", "ni", None));
            let evidence = cands[0].personal_evidence.expect("evidence");
            assert_eq!(evidence, PersonalEvidence::default(), "{privacy:?}");
        }
    }

    #[test]
    fn index_evidence_is_shadow_only_and_deduped_against_the_global_scope() {
        let mut engine = engine();
        expose(&mut engine, global_index());
        let mut cand = Candidate::whole(2, "你", 1.0);
        cand.learn_key = Some("ni".to_string());
        let mut cands = [cand];

        attach(&mut cands, &engine.memory_view(), &query("ni", "ni", None));
        let evidence = cands[0].personal_evidence.expect("evidence");
        assert!(evidence.index_memory_gain > 0.0);
        // 同一事实同时出现在全局与分域:融合取最大值,分域没有独有补充。
        assert_eq!(evidence.domain_gain.to_bits(), 0f64.to_bits());
        assert_eq!(
            evidence.whole_confirmations, 3,
            "整句确认取全局/分域最大值,不能相加"
        );
        assert!(evidence.has_whole_confirmation());
        // 影子证据不进入有效总分,也不改变旧排序分。
        assert_eq!(
            evidence.effective_personal_total().to_bits(),
            0f64.to_bits()
        );
        assert_eq!(cands[0].score.to_bits(), 1.0f64.to_bits());
        assert_eq!(cands[0].personal.to_bits(), 0f64.to_bits());
    }

    #[test]
    fn domain_only_evidence_is_recorded_once_as_a_supplement() {
        let mut engine = engine();
        engine.set_memory_snapshots(
            Some(Arc::new(
                MemoryIndexBuilder::new(MemoryRevision(11), MemoryScope::Global).build(),
            )),
            Some(domain_only_index()),
            MemoryRevision(22),
        );
        engine.set_expose_new_memory(true);
        let mut cand = Candidate::whole(2, "好", 1.0);
        cand.learn_key = Some("hao".to_string());
        let mut cands = [cand];

        attach(
            &mut cands,
            &engine.memory_view(),
            &query("hao", "hao", None),
        );
        let evidence = cands[0].personal_evidence.expect("evidence");
        assert!(evidence.index_memory_gain > 0.0);
        assert_eq!(
            evidence.domain_gain.to_bits(),
            evidence.index_memory_gain.to_bits(),
            "分域独有证据整体是补充,但只记在影子证据里"
        );
        assert_eq!(
            evidence.effective_personal_total().to_bits(),
            0f64.to_bits(),
            "补充增益不得再次计入总分"
        );
    }

    #[test]
    fn disabled_new_memory_keeps_candidates_and_scores_bit_identical() {
        let mut baseline = engine();
        let mut with_snapshot = engine();
        for engine in [&mut baseline, &mut with_snapshot] {
            user_of(engine).learn("ni", "你");
        }
        with_snapshot.set_memory_snapshots(
            Some(global_index()),
            Some(domain_index()),
            MemoryRevision(21),
        );
        assert!(!with_snapshot.expose_new_memory());

        for engine in [&mut baseline, &mut with_snapshot] {
            type_in(engine, "ni");
        }

        let bits = |engine: &Engine| -> Vec<(String, u64)> {
            engine
                .candidates_detailed()
                .iter()
                .map(|candidate| (candidate.text.clone(), candidate.score.to_bits()))
                .collect()
        };
        let expected = bits(&baseline);
        assert!(!expected.is_empty(), "输入 ni 应有候选");
        assert_eq!(bits(&with_snapshot), expected);

        // 装配后的证据仍然逐位等于旧总分,并且关闭时没有任何索引分量。
        for engine in [&baseline, &with_snapshot] {
            for (candidate, pool_candidate) in engine
                .candidates_detailed()
                .iter()
                .chain(engine.hidden_candidates().iter())
                .zip(engine.candidate_pool().iter())
            {
                let evidence = pool_candidate.personal;
                assert_eq!(
                    evidence.effective_personal_total().to_bits(),
                    candidate.personal.to_bits()
                );
                assert_eq!(evidence.index_memory_gain.to_bits(), 0f64.to_bits());
                assert_eq!(evidence.whole_confirmations, 0);
            }
        }
    }

    #[test]
    fn long_term_rollout_enables_word_then_transition_then_constructed() {
        let mut engine = engine();
        let mut builder = MemoryIndexBuilder::new(MemoryRevision(31), MemoryScope::Global);
        builder
            .push_word("nihao", WordMemory::new("你好", 6, 2.0, NOW))
            .push_transition("我们", TransitionMemory::new("你好", 5, 2.0, NOW));
        engine.set_memory_snapshots(Some(Arc::new(builder.build())), None, MemoryRevision(31));
        engine.set_expose_new_memory(true);

        let mut cand = Candidate::whole(5, "你好", 1.0);
        cand.learn_key = Some("nihao".to_string());
        let mut cands = [cand];
        attach(
            &mut cands,
            &engine.memory_view(),
            &query("nihao", "nihao", Some("我们")),
        );
        let mut evidence = cands[0].personal_evidence.expect("evidence");
        assert!(evidence.long_term_word_gain > 0.0);
        assert!(evidence.long_term_transition_gain > 0.0);
        assert_eq!(
            evidence.index_memory_gain.to_bits(),
            (evidence.long_term_word_gain + evidence.long_term_transition_gain).to_bits()
        );
        // 影子聚合与旧总分都不参与分级收益。
        assert_eq!(
            evidence.effective_personal_total().to_bits(),
            0f64.to_bits()
        );

        let word = LongTermMemoryRollout::word_only();
        let word_and_transitions = LongTermMemoryRollout::word_and_transitions();
        let full = LongTermMemoryRollout::full_local();
        assert_eq!(
            word.gain(&evidence).to_bits(),
            lueying_ranking::saturated_local_gain(evidence.long_term_word_gain)
                .unwrap()
                .to_bits()
        );
        assert_eq!(
            word_and_transitions.gain(&evidence).to_bits(),
            lueying_ranking::saturated_local_gain(
                evidence.long_term_word_gain + evidence.long_term_transition_gain
            )
            .unwrap()
            .to_bits()
        );
        assert!(word_and_transitions.gain(&evidence) > word.gain(&evidence));
        // 没有组合表达来源时第三阶不凭空加分。
        assert_eq!(
            full.gain(&evidence).to_bits(),
            word_and_transitions.gain(&evidence).to_bits()
        );
        evidence.constructed_phrase_gain = 2.0;
        assert!(full.gain(&evidence) > word_and_transitions.gain(&evidence));
        assert!(full.gain(&evidence) <= 3.0);
    }

    #[test]
    fn long_term_rollout_word_stage_changes_ordering_when_enabled() {
        fn index_for_nie() -> Arc<lueying_memory::index::MemoryIndex> {
            let mut builder = MemoryIndexBuilder::new(MemoryRevision(41), MemoryScope::Global);
            builder.push_word("ni", WordMemory::new("妮", 50, 2.0, NOW));
            Arc::new(builder.build())
        }

        let mut baseline = engine();
        let mut off = engine();
        let mut rolled = engine();
        for candidate in [&mut off, &mut rolled] {
            candidate.set_memory_snapshots(Some(index_for_nie()), None, MemoryRevision(41));
            candidate.set_expose_new_memory(true);
        }
        rolled.set_long_term_rollout(LongTermMemoryRollout::word_only());

        for candidate in [&mut baseline, &mut off, &mut rolled] {
            type_in(candidate, "ni");
        }
        let order = |engine: &Engine| -> Vec<String> {
            engine
                .candidates()
                .iter()
                .map(|text| text.to_string())
                .collect()
        };
        let base = order(&baseline);
        assert!(!base.is_empty());
        // 有快照但分级全关：顺序与基线完全相同。
        assert_eq!(order(&off), base);
        // 打开词级：目标词被有界收益抬到首位；不是靠改词库或绕过发布器。
        let enabled = order(&rolled);
        assert_ne!(enabled, base);
        assert_eq!(enabled.first().map(String::as_str), Some("妮"));
    }

    #[test]
    fn long_term_rollout_default_off_keeps_candidate_bits() {
        let mut baseline = engine();
        let mut exposed = engine();
        for engine in [&mut baseline, &mut exposed] {
            user_of(engine).learn("ni", "你");
        }
        exposed.set_memory_snapshots(
            Some(global_index()),
            Some(domain_index()),
            MemoryRevision(21),
        );
        exposed.set_expose_new_memory(true);
        exposed.set_long_term_rollout(LongTermMemoryRollout::default());

        for engine in [&mut baseline, &mut exposed] {
            type_in(engine, "ni");
        }
        let bits = |engine: &Engine| -> Vec<(String, u64)> {
            engine
                .candidates_detailed()
                .iter()
                .map(|candidate| (candidate.text.clone(), candidate.score.to_bits()))
                .collect()
        };
        let expected = bits(&baseline);
        assert!(!expected.is_empty(), "输入 ni 应有候选");
        assert_eq!(bits(&exposed), expected);
    }

    #[test]
    fn private_and_unknown_states_keep_rollout_gains_at_zero() {
        for privacy in [PrivacyState::Private, PrivacyState::Unknown] {
            let mut engine = engine();
            engine.set_memory_snapshots(
                Some(global_index()),
                Some(domain_index()),
                MemoryRevision(21),
            );
            engine.set_expose_new_memory(true);
            engine.set_long_term_rollout(LongTermMemoryRollout::full_local());
            engine.set_privacy_mode(privacy);
            let mut cand = Candidate::whole(2, "你", 1.0);
            cand.learn_key = Some("ni".to_string());
            let mut cands = [cand];

            attach(&mut cands, &engine.memory_view(), &query("ni", "ni", None));
            let evidence = cands[0].personal_evidence.expect("evidence");
            assert_eq!(evidence, PersonalEvidence::default(), "{privacy:?}");
            assert_eq!(
                engine.long_term_rollout().gain(&evidence).to_bits(),
                0f64.to_bits()
            );
        }
    }

    #[test]
    fn rollout_setter_is_visible_through_engine_config() {
        let mut engine = engine();
        assert_eq!(engine.long_term_rollout(), LongTermMemoryRollout::default());
        assert!(!engine.long_term_rollout().is_enabled());
        engine.set_long_term_rollout(LongTermMemoryRollout::word_only());
        assert_eq!(
            engine.long_term_rollout(),
            LongTermMemoryRollout::word_only()
        );
        assert_eq!(
            engine.config().long_term_rollout,
            LongTermMemoryRollout::word_only()
        );
    }

    fn type_in(engine: &mut Engine, raw: &str) {
        for ch in raw.chars() {
            let key = if ch == '\'' {
                Key::Punct(ch)
            } else {
                Key::Letter(ch)
            };
            assert!(engine.process(key).is_empty());
        }
    }
}
