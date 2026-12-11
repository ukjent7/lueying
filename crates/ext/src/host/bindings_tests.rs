//! 绑定表回归:解析归一、语法拒绝、保留组合、表内冲突与 when 过滤。

use super::{BindingTable, Input, parse};
use crate::manifest::When;

#[test]
fn parse_normalizes_order_case_and_spelling() {
    let hotkey = parse("alt+CTRL+o").unwrap();
    assert_eq!(hotkey.canonical(), "Ctrl+Alt+O");
    let twin = parse("Ctrl + Alt + O").unwrap();
    assert_eq!(hotkey, twin);
    let named = parse("ctrl+shift+pageup").unwrap();
    assert_eq!(named.canonical(), "Ctrl+Shift+PageUp");
    let fkey = parse("shift+win+f4").unwrap();
    assert_eq!(fkey.canonical(), "Shift+Win+F4");
    assert_eq!(
        parse("ctrl+windows+space").err().unwrap(),
        "热键 \"Ctrl+Win+Space\" 是系统保留组合"
    );
}

#[test]
fn parse_rejects_grammar_violations() {
    assert!(parse("Ctrl+O").is_err(), "单修饰键要拒");
    assert!(parse("Ctrl+Alt+O+P").is_err(), "多主键要拒");
    assert!(parse("Ctrl+Alt+").is_err(), "空段要拒");
    assert!(parse("Ctrl+Alt").is_err(), "缺主键要拒");
    assert!(parse("Ctrl+Ctrl+O").is_err(), "重复修饰键要拒");
    assert!(parse("Ctrl+Shift+F13").is_err(), "F 键越界要拒");
    assert!(parse("Ctrl+Alt+你好").is_err(), "主键不合法要拒");
}

#[test]
fn parse_rejects_reserved_combos() {
    for combo in [
        "Ctrl+Alt+Del",
        "Ctrl+Shift+Esc",
        "Ctrl+Win+Space",
        "Ctrl+Win+Left",
        "Ctrl+Win+Right",
        "Ctrl+Win+D",
        "Ctrl+Win+F4",
    ] {
        assert!(parse(combo).is_err(), "{combo} 应该被保留");
    }
}

#[test]
fn insert_reports_conflict_with_existing_command() {
    let mut table = BindingTable::default();
    table
        .insert("Ctrl+Alt+O", "shot.run".into(), When::Any)
        .unwrap();
    let error = table
        .insert("alt+ctrl+o", "clip.search".into(), When::Any)
        .unwrap_err();
    assert!(error.contains("已绑定 shot.run"), "{error}");
    assert_eq!(table.rows().len(), 1, "冲突的绑定不进表");
}

#[test]
fn hit_filters_by_when() {
    let mut table = BindingTable::default();
    table
        .insert("Ctrl+Alt+C", "shot.run".into(), When::Composing)
        .unwrap();
    table
        .insert("Ctrl+Alt+E", "clip.search".into(), When::Editable)
        .unwrap();
    table
        .insert("Ctrl+Alt+A", "hot.help".into(), When::Any)
        .unwrap();
    let composing = Input {
        editable: true,
        composing: true,
    };
    let editing = Input {
        editable: true,
        composing: false,
    };
    let idle = Input {
        editable: false,
        composing: false,
    };
    assert!(table.hit("ctrl+alt+c", composing).is_some());
    assert!(table.hit("ctrl+alt+c", editing).is_none());
    assert!(table.hit("ctrl+alt+c", idle).is_none());
    assert!(table.hit("ctrl+alt+e", editing).is_some());
    assert!(table.hit("ctrl+alt+e", idle).is_none());
    assert!(table.hit("ctrl+alt+a", idle).is_some(), "any 处处生效");
    assert!(
        table.hit("ctrl+alt+z", composing).is_none(),
        "没绑的组合不命中"
    );
}

/// 历史 bug `524d3bcb` 的属性网:唯一合法修饰键的任意排列都归一到同一个
/// `Hotkey`,规范串可再解析;重复、保留组合与非法键始终拒绝。
mod permutations {
    use crate::test_support::Rng;

    use crate::host::bindings::{Hotkey, NAMED_KEYS, RESERVED, parse};

    const MODS: [&str; 4] = ["Ctrl", "Alt", "Shift", "Win"];

    fn spell(modifier: &str, rng: &mut Rng) -> String {
        let choices: &[&str] = match modifier {
            "Ctrl" => &["Ctrl", "ctrl", "CONTROL", "control"],
            "Alt" => &["Alt", "alt", "ALT"],
            "Shift" => &["Shift", "shift", "SHIFT"],
            "Win" => &["Win", "win", "Windows", "WINDOWS"],
            _ => unreachable!("未知修饰键"),
        };
        rng.pick(choices).to_string()
    }

    fn permutations(items: &[&'static str]) -> Vec<Vec<&'static str>> {
        if items.is_empty() {
            return vec![Vec::new()];
        }
        let mut out = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let mut rest = items.to_vec();
            rest.remove(index);
            for mut tail in permutations(&rest) {
                tail.insert(0, item);
                out.push(tail);
            }
        }
        out
    }

    fn keys() -> Vec<(String, String)> {
        let mut keys = Vec::new();
        for letter in 'A'..='Z' {
            keys.push((letter.to_string(), letter.to_ascii_lowercase().to_string()));
        }
        for digit in '0'..='9' {
            keys.push((digit.to_string(), digit.to_string()));
        }
        for number in 1..=12 {
            keys.push((format!("F{number}"), format!("f{number}")));
        }
        for name in NAMED_KEYS {
            keys.push((name.to_string(), name.to_ascii_lowercase()));
        }
        keys
    }

    fn join(tokens: &[String], rng: &mut Rng) -> String {
        tokens
            .iter()
            .map(|token| {
                if rng.bool() {
                    format!(" {token} ")
                } else {
                    token.clone()
                }
            })
            .collect::<Vec<_>>()
            .join("+")
    }

    fn canonical(modifiers: &[&str], key: &str) -> String {
        let mut out = String::new();
        for modifier in MODS {
            if modifiers.contains(&modifier) {
                out.push_str(modifier);
                out.push('+');
            }
        }
        out.push_str(key);
        out
    }

    fn valid_cases() -> Vec<(Vec<&'static str>, String)> {
        let mut cases = Vec::new();
        for mask in 0u8..16 {
            let modifiers: Vec<&'static str> = MODS
                .iter()
                .enumerate()
                .filter(|(index, _)| mask & (1 << index) != 0)
                .map(|(_, modifier)| *modifier)
                .collect();
            if modifiers.len() < 2 {
                continue;
            }
            for (key, _) in keys() {
                let canonical = canonical(&modifiers, &key);
                if !RESERVED.contains(&canonical.as_str()) {
                    cases.push((modifiers.clone(), canonical));
                }
            }
        }
        cases
    }

    #[test]
    fn every_permutation_normalizes_and_round_trips() {
        let mut rng = Rng::new(0x524d_3bcb);
        for (modifiers, expected) in valid_cases() {
            let mut first: Option<Hotkey> = None;
            for permutation in permutations(&modifiers) {
                let tokens: Vec<String> = permutation
                    .iter()
                    .map(|modifier| spell(modifier, &mut rng))
                    .chain(std::iter::once(
                        expected.rsplit('+').next().unwrap().to_string(),
                    ))
                    .collect();
                let text = join(&tokens, &mut rng);
                let parsed = parse(&text).unwrap_or_else(|error| panic!("{text}: {error}"));
                assert_eq!(parsed.canonical(), expected, "{text}");
                assert_eq!(parse(&expected), Ok(parsed.clone()), "{expected}");
                if let Some(first) = &first {
                    assert_eq!(first, &parsed, "{text}");
                } else {
                    first = Some(parsed);
                }
            }
            assert!(first.is_some(), "{expected}");
        }
    }

    #[test]
    fn duplicate_modifiers_and_keys_are_rejected() {
        let mut rng = Rng::new(0x524d_3bcb ^ 1);
        for (modifiers, canonical) in valid_cases() {
            let key = canonical.rsplit('+').next().unwrap().to_string();
            for permutation in permutations(&modifiers) {
                // 重复一个修饰键:同义拼写也算重复。
                let mut tokens: Vec<String> = permutation
                    .iter()
                    .map(|modifier| spell(modifier, &mut rng))
                    .collect();
                let duplicate = spell(permutation[0], &mut rng);
                let at = rng.below(tokens.len() + 1);
                tokens.insert(at, duplicate);
                tokens.push(key.clone());
                assert!(
                    parse(&join(&tokens, &mut rng)).is_err(),
                    "重复修饰键: {tokens:?}"
                );

                // 重复主键。
                let mut tokens: Vec<String> = permutation
                    .iter()
                    .map(|modifier| spell(modifier, &mut rng))
                    .collect();
                tokens.push(key.clone());
                tokens.push(key.clone());
                assert!(
                    parse(&join(&tokens, &mut rng)).is_err(),
                    "重复主键: {tokens:?}"
                );
            }
        }
    }

    #[test]
    fn reserved_combos_are_rejected_in_every_spelling() {
        let mut rng = Rng::new(0x524d_3bcb ^ 2);
        for combo in RESERVED {
            let tokens: Vec<&str> = combo.split('+').collect();
            let key = *tokens.last().unwrap();
            let modifiers = &tokens[..tokens.len() - 1];
            if !MODS.contains(&key) {
                for permutation in permutations(modifiers) {
                    let mut spelled: Vec<String> = permutation
                        .iter()
                        .map(|modifier| spell(modifier, &mut rng))
                        .collect();
                    spelled.push(key.to_ascii_lowercase());
                    assert!(
                        parse(&join(&spelled, &mut rng)).is_err(),
                        "保留组合漏放: {combo}"
                    );
                }
            }
            assert!(parse(&combo.to_ascii_lowercase()).is_err(), "{combo}");
        }
    }

    #[test]
    fn too_few_modifiers_and_multiple_keys_are_rejected() {
        let mut rng = Rng::new(0x524d_3bcb ^ 3);
        for key in ["A", "F4", "Space", "PageUp"] {
            for count in 0..=1 {
                let modifiers: Vec<&str> = MODS[..count].to_vec();
                let mut tokens: Vec<String> =
                    modifiers.iter().map(|m| spell(m, &mut rng)).collect();
                tokens.push(key.to_ascii_lowercase());
                assert!(parse(&join(&tokens, &mut rng)).is_err(), "修饰键不足");
            }
            let mut tokens: Vec<String> = MODS[..2].iter().map(|m| spell(m, &mut rng)).collect();
            tokens.push(key.to_string());
            tokens.push(key.to_string());
            assert!(parse(&join(&tokens, &mut rng)).is_err(), "多主键");
        }
        for invalid in ["F0", "F13", "Del", "AB", "你好", ""] {
            assert!(
                parse(&format!("Ctrl+Alt+{invalid}")).is_err(),
                "非法键 {invalid:?} 应拒绝"
            );
        }
    }
}
