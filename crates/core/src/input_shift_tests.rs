//! 组合中 Shift / 大写字母 / 外部切模式(CapsLock)的原样上屏路径。

use std::sync::Arc;

use crate::{Config, Engine, Event, Key, Mode};
use lueying_dict::Dictionary;

fn engine() -> Engine {
    let (dict, bad) = Dictionary::from_text(
        "你\t9000\tni\n拟\t600\tni\n好\t9000\thao\n你好\t5000\tni'hao\n拟好\t800\tni'hao\n\
         世界\t9000\tshi'jie\n时间\t8000\tshi'jian\n中国\t9000\tzhong'guo\n国人\t7000\tguo'ren\n\
         人民\t9000\tren'min\n你好吗\t6000\tni'hao'ma\n新的一天\t5000\txin'de'yi'tian\n",
    );
    assert_eq!(bad, 0);
    Engine::new(Arc::new(dict), Config::default())
}

fn type_into(e: &mut Engine, raw: &str) {
    for ch in raw.chars() {
        assert!(e.process(Key::Letter(ch)).is_empty());
    }
}

#[test]
fn shift_during_composition_commits_raw_then_switches_english() {
    let mut e = engine();
    type_into(&mut e, "nihao");
    assert_eq!(e.candidates().first().map(String::as_str), Some("你好"));
    assert_eq!(
        e.process(Key::Shift),
        [Event::Commit("nihao".into()), Event::Mode(Mode::English),]
    );
    assert!(e.composition().is_none());
    assert_eq!(e.mode(), Mode::English);
    // 切到英文后的下一键直接交给宿主,不再经过中文候选。
    assert_eq!(
        e.process(Key::Letter('A')),
        [Event::Passthrough(Key::Letter('A'))]
    );
    // 原样上屏不是选词,不写用户词库。
    assert!(e.user.read().unwrap().export().is_empty());
}

#[test]
fn uppercase_letter_during_composition_commits_raw_then_uppercase() {
    let mut e = engine();
    type_into(&mut e, "ni");
    assert_eq!(e.candidates().first().map(String::as_str), Some("你"));
    assert_eq!(
        e.process(Key::Letter('A')),
        [Event::Commit("ni".into()), Event::Commit("A".into())]
    );
    assert!(e.composition().is_none());
    assert_eq!(e.mode(), Mode::Chinese);
    assert!(e.user.read().unwrap().export().is_empty());
}

#[test]
fn caps_lock_switch_path_commits_raw_before_english() {
    // CapsLock 由 TSF 发 Request::SetMode;Server 的 switch_mode 对中文组合
    // 调用 process(Key::Shift)。引擎层能验证的就是这条统一切换路径:
    // 先原样上屏,再切英文;之后的字母由大写锁定直接给出大写。
    let mut e = engine();
    type_into(&mut e, "nihao");
    assert_eq!(
        e.process(Key::Shift),
        [Event::Commit("nihao".into()), Event::Mode(Mode::English),]
    );
    assert!(e.composition().is_none());
    assert_eq!(e.mode(), Mode::English);
    assert_eq!(
        e.process(Key::Letter('A')),
        [Event::Passthrough(Key::Letter('A'))]
    );
}

/// 确定性的伪随机数,测试可复现。
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, bound: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % bound
    }
}

#[derive(Debug, Clone, Copy)]
enum Arm {
    Shift,
    Upper,
    Enter,
}

/// 落定一次组合,返回上屏事件里的第一条文本。
fn commit_first(raw: &str, arm: Arm) -> Option<String> {
    let mut e = engine();
    type_into(&mut e, raw);
    e.composition()?;
    let events = match arm {
        Arm::Shift => e.process(Key::Shift),
        Arm::Upper => e.process(Key::Letter('A')),
        Arm::Enter => e.process(Key::Enter),
    };
    events.iter().find_map(|event| match event {
        Event::Commit(text) => Some(text.clone()),
        _ => None,
    })
}

/// 不变量:任意输入串在组合中被落定,上屏的第一条必须是用户敲的原串。
///
/// 这条把「原样上屏」从三个手写例子泛化成对任意输入成立;失败时先收缩到最短反例。
/// 输入串从音节表拼出来而不是随机字母:随机字母大多拼不出候选,属性就落不到
/// 「有候选时上屏的是不是原串」这件事上,门禁会退化成对覆盖度的检查。
#[test]
fn any_composition_commits_the_typed_raw_verbatim() {
    const SYLLABLES: &[&str] = &[
        "ni", "hao", "shi", "jie", "zhong", "guo", "ren", "min", "xin", "ma", "yi", "tian",
    ];
    let mut rng = Lcg(0xC0FFEE);
    let mut checked = 0;
    let mut attempts = 0;
    for _ in 0..60 {
        let len = 1 + rng.next(3);
        let mut raw = String::new();
        for _ in 0..len {
            raw.push_str(SYLLABLES[rng.next(SYLLABLES.len())]);
        }
        for arm in [Arm::Shift, Arm::Upper, Arm::Enter] {
            attempts += 1;
            let Some(got) = commit_first(&raw, arm) else {
                continue;
            };
            checked += 1;
            if got == raw {
                continue;
            }
            // 收缩:不断删一个字符,只要还反例就继续,得到最短反例再报。
            let mut worst = raw.clone();
            let mut improved = true;
            while improved {
                improved = false;
                for cut in 0..worst.len() {
                    let mut candidate = worst.clone();
                    candidate.remove(cut);
                    match commit_first(&candidate, arm) {
                        Some(text) if text != candidate => {
                            worst = candidate;
                            improved = true;
                            break;
                        }
                        _ => {}
                    }
                }
            }
            // 反例与它对应的结果必须成对报出来,否则读的人对不上号。
            let worst_got = commit_first(&worst, arm);
            panic!("{arm:?} 下原样上屏失效:最短反例 {worst:?} -> {worst_got:?}");
        }
    }
    assert!(
        checked * 2 > attempts,
        "只验证了 {checked}/{attempts} 次,覆盖度不够,属性可能落空"
    );
}

/// 组合里有没有候选,原样落定都必须给出用户敲的原串。
#[test]
fn raw_settle_covers_empty_and_nonempty_candidate_lists() {
    let mut nonempty = engine();
    type_into(&mut nonempty, "nihao");
    assert!(!nonempty.candidates().is_empty());
    assert_eq!(
        nonempty.process(Key::Enter),
        [Event::Commit("nihao".into())]
    );

    for raw in ["qqqq", "zzzz", "vvvvv"] {
        for arm in [Arm::Shift, Arm::Upper, Arm::Enter] {
            let mut e = engine();
            type_into(&mut e, raw);
            assert!(
                e.candidates().is_empty(),
                "{raw} 本该没有候选:{:?}",
                e.candidates()
            );
            let got = commit_first(raw, arm).unwrap();
            assert_eq!(got, raw, "{arm:?} 下空候选没有原样上屏");
        }
    }
}

/// 先选一个前缀词上屏,剩余拼音再按 Shift / 大写 / Enter 原样落定。
#[test]
fn partial_commit_then_raw_settle_keeps_only_the_remainder() {
    for arm in [Arm::Shift, Arm::Upper, Arm::Enter] {
        let mut e = engine();
        type_into(&mut e, "nihao");
        let prefix = e
            .candidates_detailed()
            .iter()
            .position(|cand| !cand.full && cand.text == "你")
            .expect("词典应给出前缀「你」");
        assert!(e.set_highlight(prefix));
        assert_eq!(e.process(Key::Space), [Event::Commit("你".into())]);
        assert_eq!(e.composition().unwrap().raw, "hao");
        let events = match arm {
            Arm::Shift => e.process(Key::Shift),
            Arm::Upper => e.process(Key::Letter('A')),
            Arm::Enter => e.process(Key::Enter),
        };
        let want = match arm {
            Arm::Shift => vec![Event::Commit("hao".into()), Event::Mode(Mode::English)],
            Arm::Upper => vec![Event::Commit("hao".into()), Event::Commit("A".into())],
            Arm::Enter => vec![Event::Commit("hao".into())],
        };
        assert_eq!(events, want, "{arm:?} 下剩余输入没原样落定");
        assert!(e.composition().is_none());
    }
}

/// A-Z 每个大写字母都要走「先原文、再大写字符」这条路径,不能只抽样几个。
#[test]
fn every_uppercase_ascii_letter_settles_the_composition_raw() {
    for byte in b'A'..=b'Z' {
        let upper = byte as char;
        let mut e = engine();
        type_into(&mut e, "ni");
        assert_eq!(
            e.process(Key::Letter(upper)),
            [Event::Commit("ni".into()), Event::Commit(upper.to_string())],
            "{upper} 没有先原样落定"
        );
        assert!(e.composition().is_none());
        assert_eq!(e.mode(), Mode::Chinese);
    }
}
