//! Phase 3:双侧上下文、局部提交锚点与 Q4 编辑场景。
//!
//! 这些测试不依赖神经模型:右文通过 `collocation.bin` 的候选尾词 → 右侧
//! 开头词搭配分改变基础排序。左文与右文始终分开,未知与确认为空也分开。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use lueying_dict::Dictionary;
use lueying_dict::conditional::{
    MAGIC as CONDITIONAL_MAGIC, SLOT as CONDITIONAL_SLOT, char_key, checksum, slot,
};
use lueying_dict::gram::Gram;

use crate::{Config, ContextSide, ContextUpdateMode, Engine, Key, SurroundingContext};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn dict(text: &str) -> Arc<Dictionary> {
    let (dict, errors) = Dictionary::from_text(text);
    assert_eq!(errors, 0);
    Arc::new(dict)
}

/// 用词对分值写一张临时搭配表。测试结束由调用方删除。
fn gram(pairs: &[(&str, &str, f64)]) -> (Arc<Gram>, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "lueying-context-{}-{}.bin",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, collocation_bytes(pairs)).expect("write collocation");
    (Arc::new(Gram::open(&path).expect("open collocation")), path)
}

fn collocation_bytes(pairs: &[(&str, &str, f64)]) -> Vec<u8> {
    let mut pairs = pairs.to_vec();
    pairs.sort_by_key(|&(left, right, _)| fingerprint(left, right));
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"LYCL");
    bytes.extend_from_slice(&2u32.to_le_bytes());
    bytes.extend_from_slice(&(pairs.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    for &(left, right, _) in &pairs {
        bytes.extend_from_slice(&fingerprint(left, right).to_le_bytes());
    }
    for &(_, _, score) in &pairs {
        bytes.push((score * (255.0 / 6.0)).round() as u8);
    }
    bytes
}

/// 同目录带一份最小 LYCM 的搭配表:右文空串会走条件模型的半权 END。
fn conditional_gram() -> (Arc<Gram>, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "lueying-context-conditional-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("collocation.bin");
    std::fs::write(&path, collocation_bytes(&[])).expect("write collocation");
    std::fs::write(
        dir.join("conditional.bin"),
        conditional_bytes(&[(char_key(&['一' as u16]), [100, 0])]),
    )
    .expect("write conditional");
    (
        Arc::new(Gram::open(&path).expect("open conditional gram")),
        dir,
    )
}

fn conditional_bytes(rows: &[(u64, [i16; 2])]) -> Vec<u8> {
    let slots = rows.len() * 2 + 7;
    let mut body = vec![0u8; slots * CONDITIONAL_SLOT];
    for &(key, [p, w]) in rows {
        let mut at = slot(key, slots);
        while body[at * CONDITIONAL_SLOT..at * CONDITIONAL_SLOT + 8] != [0; 8] {
            at = (at + 1) % slots;
        }
        body[at * CONDITIONAL_SLOT..at * CONDITIONAL_SLOT + 8].copy_from_slice(&key.to_le_bytes());
        body[at * CONDITIONAL_SLOT + 8..at * CONDITIONAL_SLOT + 10]
            .copy_from_slice(&p.to_le_bytes());
        body[at * CONDITIONAL_SLOT + 10..at * CONDITIONAL_SLOT + 12]
            .copy_from_slice(&w.to_le_bytes());
    }
    let mut bytes = Vec::with_capacity(24 + body.len());
    bytes.extend_from_slice(CONDITIONAL_MAGIC);
    bytes.extend_from_slice(&(slots as u64).to_le_bytes());
    bytes.extend_from_slice(&checksum(&body).to_le_bytes());
    bytes.extend_from_slice(&body);
    bytes
}

/// 与 `crates/dict/src/gram.rs` 的 `fingerprint` 同款:词对 FNV-1a 取高 32 位。
fn fingerprint(left: &str, right: &str) -> u32 {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut hash = OFFSET;
    for &b in left.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    hash = hash.wrapping_mul(PRIME);
    for &b in right.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    (hash >> 32) as u32
}

fn engine_with(dict: Arc<Dictionary>, gram: Option<Arc<Gram>>) -> Engine {
    let mut engine = Engine::new(dict, Config::default());
    if let Some(gram) = gram {
        engine = engine.with_gram(gram);
    }
    engine
}

fn type_in(engine: &mut Engine, raw: &str) {
    for ch in raw.chars() {
        let events = engine.process(Key::Letter(ch));
        assert!(
            events.is_empty(),
            "{ch}: unexpected commit events {events:?}"
        );
    }
}

fn context(left: &str, right: Option<&str>) -> SurroundingContext {
    SurroundingContext {
        left: ContextSide::Known(left.to_string()),
        right: right.map_or(ContextSide::Unknown, |right| {
            ContextSide::Known(right.to_string())
        }),
        epoch: 1,
        sequence: 1,
        ..SurroundingContext::default()
    }
}

fn rank(engine: &Engine, text: &str) -> Option<usize> {
    engine
        .candidates_detailed()
        .iter()
        .position(|candidate| candidate.text == text)
}

const Q4_DICT: &str = "\
工事\t32094\tgong'shi
公示\t26043\tgong'shi
共识\t17148\tgong'shi
公式\t13915\tgong'shi
实验\t900\tshi'yan
试验\t1200\tshi'yan
进行\t1000\tjin'xing
研究\t1000\tyan'jiu
吧\t2767395\tba
把\t1119162\tba
";

#[test]
fn q4_right_only_promotes_the_candidate_that_fits_the_following_text() {
    let (gram, path) = gram(&[("公式", "计算", 5.0)]);
    let mut empty = engine_with(dict(Q4_DICT), Some(Arc::clone(&gram)));
    type_in(&mut empty, "gongshi");
    let before = rank(&empty, "公式").expect("formula");

    let mut right = engine_with(dict(Q4_DICT), Some(gram));
    right.set_surrounding_context(context("", Some("计算结果如下")));
    type_in(&mut right, "gongshi");
    let after = rank(&right, "公式").expect("formula");
    eprintln!("Q4 synthetic right-only: 公式 rank {before:?} -> {after:?}");
    assert!(
        after < before,
        "RightOnly did not improve 公式: {before:?} -> {after:?}"
    );
    assert_eq!(after, 0, "右边界搭配应把 公式 带到首位");
    assert_eq!(right.candidates()[0], "公式");
    let _ = std::fs::remove_file(path);
}

#[test]
fn q4_both_sides_change_ranking_without_a_neural_model() {
    // 左文「进行」没有进搭配表;只有右文「研究」与 实验 有词对。
    // 这样能单独证明句中改字时右文参与了基础排序。
    let (gram, path) = gram(&[("实验", "研究", 5.0)]);
    let mut empty = engine_with(dict(Q4_DICT), Some(Arc::clone(&gram)));
    type_in(&mut empty, "shiyan");
    let before = rank(&empty, "实验").expect("experiment");
    assert_ne!(empty.candidates()[0], "实验", "基线应不是 实验");

    let mut both = engine_with(dict(Q4_DICT), Some(gram));
    both.set_surrounding_context(context("进行", Some("研究")));
    type_in(&mut both, "shiyan");
    let after = rank(&both, "实验").expect("experiment");
    eprintln!("Q4 synthetic both: 实验 rank {before:?} -> {after:?}");
    assert!(
        after < before,
        "Both did not improve 实验: {before:?} -> {after:?}"
    );
    assert_eq!(both.candidates()[0], "实验");
    let _ = std::fs::remove_file(path);
}

#[test]
fn right_text_is_never_concatenated_into_the_left_context() {
    let mut engine = engine_with(dict(Q4_DICT), None);
    engine.set_surrounding_context(context("我喜欢", Some("的天气")));
    assert_eq!(engine.context(), "我喜欢");
    assert_eq!(engine.right_context(), Some("的天气"));
    assert_eq!(
        engine.surrounding_context().mode(),
        lueying_ranking::ContextMode::Both
    );

    let mut unknown = engine_with(dict(Q4_DICT), None);
    unknown.set_surrounding_context(context("我喜欢", None));
    assert_eq!(unknown.right_context(), None);
    assert_eq!(
        unknown.surrounding_context().mode(),
        lueying_ranking::ContextMode::LeftOnly
    );
}

#[test]
fn a_late_host_update_does_not_replace_an_interactive_candidate_list() {
    let mut engine = engine_with(dict(Q4_DICT), None);
    type_in(&mut engine, "gongshi");
    assert!(engine.candidates().len() > 1);
    assert!(engine.set_highlight(1));
    let before = engine.candidates();
    let page = engine.page();
    let highlight = engine.highlight();

    let update = engine.update_surrounding_context(
        context("计算结果如下", Some("的天气")),
        ContextUpdateMode::RefreshImmediately,
    );
    assert!(update.applied);
    assert!(!update.refreshed, "翻页后不得替换已展示名单");
    assert_eq!(engine.candidates(), before);
    assert_eq!(engine.page(), page);
    assert_eq!(engine.highlight(), highlight);
}

#[test]
fn local_committed_text_is_merged_once_when_the_host_reads_it_back() {
    let mut engine = engine_with(dict(Q4_DICT), None);
    engine.set_surrounding_context(context("我喜欢", Some("的天气")));
    engine.push_context("今天");
    assert_eq!(engine.context(), "我喜欢今天");

    // 宿主读回已经包含局部提交:不能变成「我喜欢今天今天」。
    engine.update_surrounding_context(
        context("我喜欢今天", Some("的天气")),
        ContextUpdateMode::ForNextInput,
    );
    assert_eq!(engine.context(), "我喜欢今天");

    // 宿主读数仍含片段时也不重复;右文保持独立。
    engine.update_surrounding_context(
        context("我喜欢今天", Some("的天气")),
        ContextUpdateMode::ForNextInput,
    );
    assert_eq!(engine.context(), "我喜欢今天");
    assert_eq!(engine.right_context(), Some("的天气"));
}

/// 编辑意图穿过 Core:替换语义保留、变化算锚点变化、局部提交补出局部补全。
#[test]
fn edit_intent_survives_the_context_update_and_bumps_the_anchor() {
    let mut engine = engine_with(dict(Q4_DICT), None);
    engine.set_surrounding_context(context("我喜欢", Some("的天气")));
    assert_eq!(engine.edit_intent(), crate::EditIntent::Continuation);
    let before = engine.anchor_revision();

    // 宿主报告非空选区:上下文变成替换语义,左/右文本身没动。
    let replacement = SurroundingContext::for_replacement("我喜欢", "的天气");
    let update = engine.update_surrounding_context(replacement, ContextUpdateMode::ForNextInput);
    assert!(update.applied);
    assert_eq!(
        engine.surrounding_context().edit_intent,
        crate::EditIntent::ReplaceSelection
    );
    assert_eq!(engine.edit_intent(), crate::EditIntent::ReplaceSelection);
    assert!(
        engine.anchor_revision() > before,
        "编辑意图变化必须算锚点变化"
    );
    // 被替换的选区正文从不出现在右文里。
    assert_eq!(engine.right_context(), Some("的天气"));

    // 同样的左右文与意图再报一次:不是锚点变化,版本不再递增。
    let stable = engine.anchor_revision();
    engine.update_surrounding_context(
        SurroundingContext::for_replacement("我喜欢", "的天气"),
        ContextUpdateMode::ForNextInput,
    );
    assert_eq!(engine.anchor_revision(), stable);

    // 回到普通续写也必须被感知。
    engine.update_surrounding_context(
        context("我喜欢", Some("的天气")),
        ContextUpdateMode::ForNextInput,
    );
    assert_eq!(engine.edit_intent(), crate::EditIntent::Continuation);
    assert!(engine.anchor_revision() > stable);
}

#[test]
fn a_local_commit_alone_turns_a_continuation_into_a_local_completion() {
    let mut engine = engine_with(dict(Q4_DICT), None);
    engine.set_surrounding_context(context("我喜欢", Some("的天气")));
    assert_eq!(engine.edit_intent(), crate::EditIntent::Continuation);
    // 本会话刚上屏的局部片段还没被宿主读回:这就是局部补全。
    engine.push_context("今天");
    assert_eq!(
        engine.surrounding_context().edit_intent,
        crate::EditIntent::Continuation,
        "宿主事实没变"
    );
    assert_eq!(engine.edit_intent(), crate::EditIntent::LocalCompletion);
    // 宿主读回包含该片段之后,局部前缀被清除,意图回到普通续写。
    engine.update_surrounding_context(
        context("我喜欢今天", Some("的天气")),
        ContextUpdateMode::ForNextInput,
    );
    assert_eq!(engine.edit_intent(), crate::EditIntent::Continuation);
}

#[test]
fn private_mode_also_clears_the_edit_intent() {
    let mut engine = engine_with(dict(Q4_DICT), None);
    let mut replacement = SurroundingContext::for_replacement("我喜欢", "的天气");
    replacement.private = true;
    engine.update_surrounding_context(replacement, ContextUpdateMode::RefreshImmediately);
    assert_eq!(
        engine.surrounding_context().edit_intent,
        crate::EditIntent::Continuation,
        "私密输入没有可用的选区证据"
    );
    assert_eq!(engine.context(), "");
    assert_eq!(engine.right_context(), None);
}

#[test]
fn private_mode_discards_both_sides_and_rejects_late_updates() {
    let mut engine = engine_with(dict(Q4_DICT), None);
    engine.set_surrounding_context(context("我喜欢", Some("的天气")));
    engine.set_privacy_mode(crate::PrivacyMode::Private);
    assert_eq!(engine.context(), "");
    assert_eq!(engine.right_context(), None);
    assert!(engine.surrounding_context().private);

    let update = engine.update_surrounding_context(
        context("新文本", Some("新右文")),
        ContextUpdateMode::RefreshImmediately,
    );
    assert!(!update.applied, "私密状态下晚到上下文必须被拒绝");
    assert_eq!(engine.context(), "");
    assert_eq!(engine.right_context(), None);
}

#[test]
fn legacy_dollar_is_ignored_for_unknown_and_punctuated_right_context() {
    const BA: &str = "\
吧\t100\tba
把\t200\tba
";
    let (gram, path) = gram(&[("吧", "$", 5.0)]);
    let mut unknown = engine_with(dict(BA), Some(Arc::clone(&gram)));
    unknown.set_surrounding_context(context("我们走", None));
    type_in(&mut unknown, "ba");
    assert_eq!(
        unknown.candidates()[0],
        "把",
        "未知右文不能触发 LYCL 的旧句末奖励"
    );

    let mut right = engine_with(dict(BA), Some(gram));
    right.set_surrounding_context(context("我们走", Some("。")));
    type_in(&mut right, "ba");
    assert_eq!(
        right.candidates()[0],
        "把",
        "右文确认存在时输入串结束不是句末,不能发 $ 奖励"
    );
    let _ = std::fs::remove_file(path);
}

/// 已确认空右文只在条件模型存在时计入使用指标;`Unknown` 永远不计。
#[test]
fn right_context_used_counts_confirmed_empty_only_with_a_conditional_model() {
    let (conditional, dir) = conditional_gram();

    let mut unknown = engine_with(dict(Q4_DICT), Some(Arc::clone(&conditional)));
    unknown.set_surrounding_context(context("", None));
    type_in(&mut unknown, "gongshi");
    assert!(!unknown.right_context_used(), "Unknown 右文不得计入");

    let mut empty = engine_with(dict(Q4_DICT), Some(Arc::clone(&conditional)));
    empty.set_surrounding_context(context("", Some("")));
    type_in(&mut empty, "gongshi");
    assert!(
        empty.right_context_used(),
        "已确认空右文触发条件模型半权 END,应计入"
    );

    let mut text = engine_with(dict(Q4_DICT), Some(conditional));
    text.set_surrounding_context(context("", Some("进行测试")));
    type_in(&mut text, "gongshi");
    assert!(text.right_context_used(), "已确认非空右文应计入");

    // 没有条件模型时,空右文没有可用的边界分,不能虚报使用。
    let (plain, plain_path) = gram(&[]);
    let mut plain_empty = engine_with(dict(Q4_DICT), Some(plain));
    plain_empty.set_surrounding_context(context("", Some("")));
    type_in(&mut plain_empty, "gongshi");
    assert!(!plain_empty.right_context_used());

    let _ = std::fs::remove_file(plain_path);
    let _ = std::fs::remove_dir_all(dir);
}

/// 统一权限:应用禁学只能收紧,普通 Context 不能把它覆盖回可学习。
#[test]
fn app_disabled_learning_stays_disabled_across_normal_context() {
    let mut engine = engine_with(dict(Q4_DICT), None);
    let mut input = crate::MemoryPolicyInput::normal();
    input.app_learning = Some(crate::LearningMode::Disabled);

    let access = engine.apply_memory_policy(&input);
    assert_eq!(access.learning, crate::LearningMode::Disabled);
    assert!(!access.can_capture);
    assert!(!access.can_persist);

    // 后续普通 Context:隐私状态回到 Normal,但应用禁学仍在。
    let access = engine.apply_memory_policy(&input);
    assert_eq!(access.privacy, crate::PrivacyState::Normal);
    assert_eq!(access.learning, crate::LearningMode::Disabled);
    assert!(!access.can_capture, "普通 Context 不得覆盖应用禁学");
    assert!(!access.can_persist);
}

/// Unknown / Private 全关权限,清空双侧正文,并在受限状态切换时递增代次。
#[test]
fn restricted_privacy_denies_everything_and_bumps_generation() {
    let mut engine = engine_with(dict(Q4_DICT), None);
    engine.set_surrounding_context(context("我喜欢", Some("的天气")));
    assert_eq!(engine.context(), "我喜欢");
    assert_eq!(engine.right_context(), Some("的天气"));

    let mut input = crate::MemoryPolicyInput::normal();
    input.privacy = crate::PrivacyState::Private;
    let private = engine.apply_memory_policy(&input);
    assert!(private.is_restricted());
    assert!(!private.can_read_host);
    assert!(!private.can_capture);
    assert!(!private.can_expose);
    assert!(!private.can_persist);
    assert!(!private.can_use_neural_memory);
    assert!(!private.can_record_evaluation);
    assert_eq!(private.privacy_generation, 1);
    assert_eq!(engine.context(), "");
    assert_eq!(engine.right_context(), None);
    assert!(engine.surrounding_context().private);

    // 回到普通范围恢复学习,但旧代次保留。
    input.privacy = crate::PrivacyState::Normal;
    let normal = engine.apply_memory_policy(&input);
    assert!(normal.can_capture);
    assert_eq!(normal.privacy_generation, 1);

    // 切到 Unknown 同样 fail-closed 并再次递增。
    input.privacy = crate::PrivacyState::Unknown;
    engine.set_surrounding_context(context("新文本", Some("新右文")));
    let unknown = engine.apply_memory_policy(&input);
    assert!(unknown.is_restricted());
    assert!(!unknown.can_read_host);
    assert!(!unknown.can_capture);
    assert!(!unknown.can_expose);
    assert!(!unknown.can_persist);
    assert_eq!(unknown.privacy_generation, 2);
    assert_eq!(engine.context(), "");
    assert_eq!(engine.right_context(), None);

    // Unknown 期间晚到的普通上下文仍被拒绝。
    let update = engine.update_surrounding_context(
        context("晚到文本", Some("晚到右文")),
        ContextUpdateMode::RefreshImmediately,
    );
    assert!(!update.applied);
    assert_eq!(engine.context(), "");
    assert_eq!(engine.right_context(), None);

    // 受限状态下调用旧接口 set_learning(true) 不能重新打开学习;
    // 切回普通范围后也必须重新按策略授权。
    engine.set_learning(true);
    assert!(!engine.memory_access().can_capture);
    engine.set_privacy_mode(crate::PrivacyState::Normal);
    assert!(!engine.memory_access().can_capture);
}

/// 个人数据读取隔离:私密 / 未知 / 显式关闭暴露时,解码出来的候选里个人专属词、
/// 置顶与个人加分必须全部为 0,词序联想同样为空;切回普通范围立刻恢复。
///
/// 对照基线是同一份词典、空用户词库的全新引擎:两边候选逐条相同,才说明私密
/// 输入没有读任何个人数据。恢复那一步同时验证解码缓存失效——私密期间缓存的是
/// 空视图,切回普通范围后不能继续用它。
#[test]
fn personal_reads_vanish_under_every_unexposed_range() {
    const NOW: u64 = 1_800_000_000;
    crate::set_sim_now(NOW);
    const DICT: &str = "\
共识\t17148\tgong'shi
工事\t32094\tgong'shi
公式\t13915\tgong'shi
实验\t900\tshi'yan
你好\t100\tni'hao
";
    // 用户专属词不在词典里:它出现在候选里只可能来自个人词库。
    const PERSONAL: &str = "巩诗";
    const PINNED: &str = "共识";
    const KEY: &str = "gongshi";

    let mut engine = engine_with(dict(DICT), None);
    engine.set_page_size(10);
    {
        let mut user = engine.user.write().unwrap_or_else(|p| p.into_inner());
        // 两次才过「首次不算证据」的门槛:层级与词序联想都按第二次使用计。
        user.learn("gong'shi", PERSONAL);
        user.learn("gong'shi", PERSONAL);
        user.pin(KEY, PINNED);
        for _ in 0..2 {
            user.learn_transitions(Some("你好"), &[PINNED.to_string()]);
        }
    }

    // 普通模式基线:个人词召回、置顶占首位、词序联想可用。
    type_in(&mut engine, KEY);
    let personal_at = rank(&engine, PERSONAL).expect("普通模式应召回用户专属词");
    assert!(engine.candidates_detailed()[personal_at].personal > 0.0);
    assert!(engine.candidates_detailed()[personal_at].learned);
    assert_eq!(engine.candidates()[0], PINNED);
    assert!(engine.candidates_detailed()[0].pinned);
    assert!(
        engine
            .predict_after("你好", 3)
            .iter()
            .any(|word| word.text == PINNED),
        "普通模式应有用户词序联想"
    );

    // 空用户词库的同词典引擎:受限状态下的候选必须与它逐条一致。
    let mut empty = engine_with(dict(DICT), None);
    empty.set_page_size(10);
    type_in(&mut empty, KEY);
    let baseline = empty.candidates();
    let exposed = engine.candidates();
    assert_ne!(exposed, baseline, "普通模式基线本身必须看得见个人数据");

    let check = |engine: &mut Engine, label: &str| {
        engine.clear_comp();
        type_in(engine, KEY);
        assert_eq!(
            engine.candidates(),
            baseline,
            "{label}: 候选不得受个人数据影响"
        );
        assert!(
            engine.candidates_detailed().iter().all(|cand| !cand.pinned),
            "{label}: 置顶必须全部失效"
        );
        assert!(
            engine
                .candidates_detailed()
                .iter()
                .all(|cand| cand.personal <= 0.0),
            "{label}: 个人加分必须为 0"
        );
        assert!(
            engine
                .candidates_detailed()
                .iter()
                .all(|cand| !cand.learned),
            "{label}: 个人词命中必须为 0"
        );
        assert!(
            engine.predict_after("你好", 3).is_empty(),
            "{label}: 词序联想必须为空"
        );
    };

    engine.set_privacy_mode(crate::PrivacyState::Private);
    check(&mut engine, "Private");

    engine.set_privacy_mode(crate::PrivacyState::Unknown);
    check(&mut engine, "Unknown");

    // 普通范围 + 显式关闭暴露:仍可继续学习,但旧个人记忆不得读出。
    engine.set_privacy_mode(crate::PrivacyState::Normal);
    let mut input = crate::MemoryPolicyInput::normal();
    input.expose_enabled = false;
    let access = engine.apply_memory_policy(&input);
    assert_eq!(access.privacy, crate::PrivacyState::Normal);
    assert!(!access.can_expose, "显式关闭暴露要落到有效权限上");
    assert!(access.can_capture, "关闭暴露不等于关闭学习");
    check(&mut engine, "expose=false");

    // 切回普通范围:个人词、置顶与词序联想立刻恢复,缓存没有残留空视图。
    let access = engine.apply_memory_policy(&crate::MemoryPolicyInput::normal());
    assert!(access.can_expose);
    engine.clear_comp();
    type_in(&mut engine, KEY);
    assert_eq!(engine.candidates(), exposed, "恢复后应与普通模式一致");
    let personal_at = rank(&engine, PERSONAL).expect("恢复后应重新召回用户专属词");
    assert!(engine.candidates_detailed()[personal_at].personal > 0.0);
    assert_eq!(engine.candidates()[0], PINNED);
    assert!(engine.candidates_detailed()[0].pinned);
    assert!(
        engine
            .predict_after("你好", 3)
            .iter()
            .any(|word| word.text == PINNED),
        "恢复后词序联想应回到普通模式"
    );
    crate::set_sim_now(0);
}
