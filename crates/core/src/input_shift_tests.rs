//! 组合中 Shift / 大写字母 / 外部切模式(CapsLock)的原样上屏路径。

use std::sync::Arc;

use crate::{Config, Engine, Event, Key, Mode};
use lueying_dict::Dictionary;

fn engine() -> Engine {
    let (dict, bad) = Dictionary::from_text(
        "你\t9000\tni\n拟\t600\tni\n好\t9000\thao\n你好\t5000\tni'hao\n拟好\t800\tni'hao\n",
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
    if e.composition().is_none() {
        return None;
    }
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
#[test]
fn any_composition_commits_the_typed_raw_verbatim() {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
    let mut rng = Lcg(0xC0FFEE);
    let mut checked = 0;
    for _ in 0..40 {
        let len = 1 + rng.next(8);
        let mut raw = String::new();
        for _ in 0..len {
            raw.push(ALPHABET[rng.next(ALPHABET.len())] as char);
        }
        for arm in [Arm::Shift, Arm::Upper, Arm::Enter] {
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
            panic!("{arm:?} 下原样上屏失效:最短反例 {worst:?} -> {got:?}");
        }
    }
    assert!(checked > 100, "只验证了 {checked} 次");
}