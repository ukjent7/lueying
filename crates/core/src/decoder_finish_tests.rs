use std::sync::Arc;

use crate::{Config, Engine, Event, Key};
use lueying_dict::Dictionary;

fn engine() -> Engine {
    let (d, bad) = Dictionary::from_text(
        "你\t9000\tni\n拟\t600\tni\n好\t9000\thao\n你好\t5000\tni'hao\n拟好\t800\tni'hao\n\
         世\t3000\tshi\n界\t2500\tjie\n世界\t4000\tshi'jie\n视界\t400\tshi'jie\n\
         妮\t500\tni\n泥\t400\tni\n号\t3500\thao\n浩\t2000\thao\n毫\t1000\thao\n\
         吗\t7500\tma\n马\t3000\tma\n码\t1500\tma\n",
    );
    assert_eq!(bad, 0);
    Engine::new(Arc::new(d), Config::default())
}

fn type_into(e: &mut Engine, raw: &str) {
    for ch in raw.chars() {
        assert!(e.process(Key::Letter(ch)).is_empty());
    }
}

fn pick(e: &mut Engine, text: &str, full: bool) {
    let index = e
        .cands
        .iter()
        .position(|c| c.text == text && c.full == full)
        .unwrap();
    assert_eq!(e.pick(index), [Event::Commit(text.to_string())]);
}

fn shape(e: &Engine) -> (usize, usize) {
    (
        e.charts.charts.iter().map(|c| c.columns.len()).sum(),
        e.charts.lexicon_cache.hits.len(),
    )
}

fn live(e: &Engine) {
    let (columns, hits) = shape(e);
    assert!(columns > 0 && hits > 0, "columns={columns} hits={hits}");
}

#[test]
fn partial_selection_keeps_the_remainder_and_only_final_learning_discards() {
    let mut e = engine();
    type_into(&mut e, "nihaoshijie");
    pick(&mut e, "拟好", false);
    assert_eq!(e.composition().unwrap().raw, "shijie");
    assert!(e.composition_committed());
    assert_eq!(e.context(), "拟好");
    live(&e);
    assert_eq!(e.charts.user.0, e.user.read().unwrap().revision());
    let caps = (
        e.charts.charts.capacity(),
        e.charts.lexicon_cache.hits.capacity(),
        e.cands.capacity(),
    );
    pick(&mut e, "世界", true);
    assert!(e.composition().is_none());
    assert_eq!(e.context(), "拟好世界");
    assert!(e.charts.user.0 < e.user.read().unwrap().revision());
    assert_eq!(shape(&e), (0, 0));
    assert_eq!(
        caps,
        (
            e.charts.charts.capacity(),
            e.charts.lexicon_cache.hits.capacity(),
            e.cands.capacity()
        )
    );
    let words = e.user.read().unwrap().export();
    for record in [
        "w\tni'hao\t拟好\t1\t",
        "w\tshi'jie\t世界\t1\t",
        "w\tni'hao'shi'jie\t拟好世界\t1\t",
        "r\tnihaoshijie\t拟好世界\t1\t",
        "t\t拟好\t世界\t1\t",
    ] {
        assert!(words.contains(record), "{words}");
    }
}

#[test]
fn fragment_word_bonus_requires_matching_context_after_profile_import() {
    let mut trained = engine();
    for _ in 0..3 {
        trained.set_context("今天");
        type_into(&mut trained, "nihaoshijie");
        pick(&mut trained, "拟好", false);
        pick(&mut trained, "世界", true);
    }
    let profile = trained.export_user();
    assert!(profile.contains("w\tni'hao\t拟好\t3\t"), "{profile}");
    assert!(
        profile.lines().any(|line| {
            line.starts_with("f\tni'hao\t拟好\t3\t") && line.ends_with("\t今天")
        }),
        "{profile}"
    );

    let mut restored = engine();
    restored.import_user(&profile);
    assert_eq!(restored.export_user(), profile);
    for (context, boosted) in [("是今天", true), ("明天", false), ("今天。", false)] {
        restored.set_context(context);
        type_into(&mut restored, "nh");
        let cand = restored
            .cands
            .iter()
            .find(|c| c.full && c.text == "拟好")
            .unwrap();
        assert_eq!(cand.personal > 0.0, boosted, "{context}: {cand:?}");
        assert!(restored.process(Key::Esc).is_empty());
    }
}

#[test]
fn cancel_raw_and_context_only_commit_keep_reusable_entries() {
    let mut e = engine();
    e.set_learning(false);
    e.set_context("今天");
    type_into(&mut e, "nihao");
    live(&e);
    let before = shape(&e);
    assert!(e.process(Key::Esc).is_empty());
    assert_eq!(shape(&e), before);
    type_into(&mut e, "nihao");
    assert_eq!(e.finalize_raw().as_deref(), Some("nihao"));
    assert_eq!(shape(&e), before);
    type_into(&mut e, "nihao");
    pick(&mut e, "你好", true);
    assert_eq!(e.context(), "今天你好");
    assert_eq!(shape(&e), before);
    // A real host may set exactly the previous context at next composition start.
    e.set_context("今天");
    type_into(&mut e, "nihao");
    assert_eq!(e.cands[0].text, "你好");
    assert!(e.user.read().unwrap().export().is_empty());
}

#[test]
fn learned_lock_in_a_clause_requires_literal_key_evidence() {
    let mut e = engine();
    {
        let mut user = e.user.write().unwrap();
        for _ in 0..3 {
            user.learn("ni'hao", "拟好");
            user.learn_raw("nihao", "拟好", "今天");
        }
    }
    for (context, typed, locked) in [
        ("昨天。", "nh", true),
        ("今天", "nh", false),
        ("今天", "nihao", true),
        // 击键缓存只在上屏时见过的左邻下回放:同一击键串换个语境不硬锁。
        ("明天", "nihao", false),
    ] {
        e.set_context(context);
        type_into(&mut e, typed);
        let cand = e.cands.iter().find(|c| c.full && c.text == "拟好").unwrap();
        assert!(
            cand.trusted && cand.learned && cand.personal > 0.0,
            "{cand:?}"
        );
        assert!(cand.level >= crate::user::PROMOTE_LEVEL, "{cand:?}");
        assert_eq!(cand.learned_enough(), locked, "{context:?}, {typed}");
        assert!(e.process(Key::Esc).is_empty());
    }
}

#[test]
fn foreign_learning_changes_ranking_after_esc_but_does_not_touch_active_charts() {
    let mut a = engine();
    let mut b = engine().with_user(a.user.clone());
    type_into(&mut a, "nihao");
    assert_eq!(a.cands[0].text, "你好");
    let before = shape(&a);
    for _ in 0..3 {
        type_into(&mut b, "nihao");
        pick(&mut b, "拟好", true);
    }
    assert!(a.process(Key::Left).is_empty()); // cursor motion, not a new decode
    assert_eq!(shape(&a), before);
    assert!(a.process(Key::Esc).is_empty());
    assert_eq!(shape(&a), (0, 0));
    type_into(&mut a, "nihao");
    assert_eq!(a.cands[0].text, "拟好");
    assert!(a.cands[0].learned_enough());
}

#[test]
fn stale_raw_and_empty_buffer_exits_check_the_same_real_transition() {
    for path in 0..4 {
        let mut e = engine();
        type_into(&mut e, "n");
        live(&e);
        e.user.write().unwrap().learn("ni", "拟"); // another host
        match path {
            0 => assert_eq!(e.process(Key::Backspace), []),
            1 => assert_eq!(e.process(Key::Enter), [Event::Commit("n".into())]),
            2 => assert_eq!(e.finalize_raw().as_deref(), Some("n")),
            _ => e.set_mode(crate::Mode::English),
        }
        assert!(e.composition().is_none());
        assert_eq!(shape(&e), (0, 0));
    }
    // Calling clear_comp with *no* composition is not a finish event.
    let mut e = engine();
    type_into(&mut e, "nihao");
    e.process(Key::Esc);
    let before = shape(&e);
    e.user.write().unwrap().learn("ni", "拟");
    e.set_mode(crate::Mode::English);
    assert_eq!(shape(&e), before);
}

#[test]
fn segmented_candidates_are_reachable_before_whole_reading_overflow() {
    let mut e = engine();
    e.set_page_size(5);
    type_into(&mut e, "nihao");
    let single = e
        .cands
        .iter()
        .position(|c| !c.full && c.text == "你")
        .unwrap();
    assert!(single < e.page_size());
    assert!(e.cands[..single].iter().all(|c| c.full));
    assert!(e.set_highlight(single));
    assert_eq!(e.pick_in_page(single % 5), [Event::Commit("你".into())]);
    assert_eq!(e.composition().unwrap().raw, "hao");

    let mut e = engine();
    type_into(&mut e, "nihaoma");
    let pair = e
        .cands
        .iter()
        .position(|c| !c.full && c.text == "你好")
        .unwrap();
    let single = e
        .cands
        .iter()
        .position(|c| !c.full && c.text == "你")
        .unwrap();
    assert!(pair < single);
    assert!(single < 2 * e.page_size());
    assert_eq!(e.pick(pair), [Event::Commit("你好".into())]);
    assert_eq!(e.composition().unwrap().raw, "ma");
}

#[test]
fn whole_pair_evidence_survives_visible_reorder() {
    let (dict, bad) =
        Dictionary::from_text("黎曼\t1000\tli'man\n日漫\t1000\tri'man\n猜想\t1000\tcai'xiang\n");
    assert_eq!(bad, 0);
    let dict = Arc::new(dict);
    let records = [("黎曼", "猜想", 85u8), ("猜想", "$", 42u8)];
    let mut keyed: Vec<(u32, u8)> = records
        .iter()
        .map(|&(left, right, q)| {
            let fp = format!("{left}\0{right}")
                .bytes()
                .fold(0xcbf29ce484222325_u64, |hash, b| {
                    (hash ^ u64::from(b)).wrapping_mul(0x100000001b3)
                })
                >> 32;
            (fp as u32, q)
        })
        .collect();
    keyed.sort_by_key(|&(fp, _)| fp);
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"LYCL");
    bytes.extend_from_slice(&2u32.to_le_bytes());
    bytes.extend_from_slice(&(keyed.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    for &(fp, _) in &keyed {
        bytes.extend_from_slice(&fp.to_le_bytes());
    }
    bytes.extend(keyed.iter().map(|&(_, q)| q));
    let path =
        std::env::temp_dir().join(format!("lueying-pair-evidence-{}.bin", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    let gram = Arc::new(lueying_dict::gram::Gram::open(&path).unwrap());

    for key in ["limancaixiang", "rimancaixiang"] {
        let mut e = Engine::new(Arc::clone(&dict), Config::default()).with_gram(Arc::clone(&gram));
        e.set_learning(false);
        type_into(&mut e, key);
        let snapshot = crate::session::snapshot(&e).unwrap();
        let supported = snapshot
            .texts
            .iter()
            .position(|text| text == "黎曼猜想")
            .unwrap();
        assert!(snapshot.facts[supported].lexical_evidence);
        assert_eq!(snapshot.facts[supported].edited, key.starts_with('r'));
        let rival = snapshot
            .texts
            .iter()
            .position(|text| text == "日漫猜想")
            .unwrap();
        assert!(!snapshot.facts[rival].lexical_evidence);
        if key.starts_with('r') {
            assert_eq!(rival, 0);
            assert!(!snapshot.facts.iter().any(|fact| fact.evidence_anchor));
            continue;
        }
        assert_eq!(supported, 0);
        assert!(snapshot.facts[supported].evidence_anchor);

        assert!(e.reorder_candidates(&[rival, 0]));
        assert_eq!(e.cands[0].text, "日漫猜想");
        let snapshot = crate::session::snapshot(&e).unwrap();
        let original = snapshot
            .texts
            .iter()
            .position(|text| text == "黎曼猜想")
            .unwrap();
        assert!(snapshot.facts[original].evidence_anchor);
        assert_eq!(
            snapshot
                .facts
                .iter()
                .filter(|fact| fact.evidence_anchor)
                .count(),
            1
        );

        assert!(e.process(Key::Esc).is_empty());
        type_into(&mut e, "riman");
        assert_eq!(e.cands[0].text, "日漫");
        let snapshot = crate::session::snapshot(&e).unwrap();
        assert!(!snapshot.facts[0].evidence_anchor);
    }

    drop(gram);
    drop(dict);
    let _ = std::fs::remove_file(path);
}

/// 候选快照:文本、分数(逐位)、切分、整串标志与词频。
type Snap = (String, u64, Vec<(usize, usize)>, bool, u64);

fn snapshot(e: &Engine) -> Vec<Snap> {
    e.cands
        .iter()
        .map(|c| {
            (
                c.text.clone(),
                c.score.to_bits(),
                c.spans.clone(),
                c.full,
                c.freq,
            )
        })
        .collect()
}

fn letters(raw: &str) -> Vec<Key> {
    raw.chars().map(Key::Letter).collect()
}

/// 回放一串按键;`cold` 为真时在最后一个键之前丢掉前缀图与 root 缓存,
/// 让这一次按键与全新进程逐位等价。
fn replay(keys: &[Key], context: &str, cold: bool) -> (Engine, Vec<Snap>) {
    let mut e = engine();
    e.set_context(context);
    let (last, head) = keys.split_last().expect("至少一个按键");
    for key in head {
        e.process(*key);
    }
    if cold {
        e.charts = Default::default();
    }
    e.process(*last);
    let snap = snapshot(&e);
    (e, snap)
}

/// 当前组合对应的那张前缀图跳过了几个 root。
fn skipped_roots(e: &Engine) -> usize {
    let raw = e.composition().map_or_else(String::new, |c| c.raw.clone());
    e.charts
        .charts
        .iter()
        .filter(|chart| chart.raw == raw)
        .map(|chart| chart.roots.skipped)
        .max()
        .unwrap_or(0)
}

#[test]
fn incremental_roots_match_a_cold_decode() {
    let mut backspace = letters("nihaoshijie");
    backspace.push(Key::Backspace);
    // 延长:整串仍然读得通,只有末尾的可完成性变化。
    let mut extend = letters("nihaoshijie");
    extend.push(Key::Letter('n'));
    let cases = [
        // 退格:旧终点都在待重算列之前,整段 root 可以跳过。
        (backspace, "", true),
        (extend, "今天", true),
        // 跨界换位:`nhiao` 由一次换位读出 `ni` + `ha` + `o`,手误只占一个名额。
        (letters("nhiao"), "", false),
    ];
    for (keys, context, expect_skip) in cases {
        let (warm, warm_cands) = replay(&keys, context, false);
        if expect_skip {
            assert!(
                skipped_roots(&warm) > 0,
                "增量解码没有跳过任何 root: {keys:?}"
            );
        }
        let (_, cold_cands) = replay(&keys, context, true);
        assert_eq!(warm_cands, cold_cands, "{keys:?}");
    }
}

#[test]
fn root_reuse_follows_context_and_user_revision() {
    // 上文变化:前缀图与 root 缓存整体作废,重算结果与冷启动一致。
    let mut warm = engine();
    warm.set_context("今天");
    type_into(&mut warm, "nihaoshi");
    warm.set_context("明天");
    type_into(&mut warm, "j");
    let warm_cands = snapshot(&warm);
    let mut cold = engine();
    cold.set_context("明天");
    type_into(&mut cold, "nihaoshij");
    assert_eq!(warm_cands, snapshot(&cold));

    // 用户词库修订:上屏之后 revision 变了,下一次解码不能再吃旧缓存。
    let mut learned = engine();
    type_into(&mut learned, "nihaoshijie");
    pick(&mut learned, "拟好", false);
    pick(&mut learned, "世界", true);
    assert!(learned.composition().is_none());
    type_into(&mut learned, "nihaoshi");
    let warm_cands = snapshot(&learned);
    let context = learned.context().to_string();
    let mut cold = engine();
    cold.import_user(&learned.export_user());
    cold.set_context(&context);
    type_into(&mut cold, "nihaoshi");
    assert_eq!(warm_cands, snapshot(&cold));
}
