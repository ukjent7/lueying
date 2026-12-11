//! `replay` 的回归:按键行解析、无头回放输出、触发词注入与配置读取。

use std::fs;
use std::path::{Path, PathBuf};

use lueying_core::Key;

use super::{ReplayArgs, parse_line, replay_with, run};

fn temp_root(tag: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("lueying-replay-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).expect("建临时目录");
    base
}

fn write_script(root: &Path, text: &str) -> PathBuf {
    let path = root.join("script.txt");
    fs::write(&path, text).expect("写脚本");
    path
}

fn ext_pack(root: &Path, id: &str, command: &str, title: &str) {
    let dir = root.join(id);
    fs::create_dir_all(&dir).expect("建扩展目录");
    let manifest = format!(
        r#"{{"id":"{id}","name":"演示","version":"1.0.0","api": 4,"wasm":"extension.wasm","activate":{{"commands":[{{"id":"{command}","title":"{title}"}}]}}}}"#
    );
    fs::write(dir.join("manifest.json"), manifest).expect("写清单");
}

fn args(script: &Path) -> ReplayArgs {
    ReplayArgs {
        script: Some(script.to_path_buf()),
        config: None,
        triggers: Vec::new(),
    }
}

#[test]
fn parse_line_maps_keys_and_rejects_junk() {
    assert_eq!(
        parse_line("nihao").expect("字母行"),
        vec![
            Key::Letter('n'),
            Key::Letter('i'),
            Key::Letter('h'),
            Key::Letter('a'),
            Key::Letter('o'),
        ]
    );
    assert_eq!(
        parse_line("<Space>,5'").expect("混合行"),
        vec![Key::Space, Key::Punct(','), Key::Digit(5), Key::Punct('\''),]
    );
    assert_eq!(
        parse_line("<esc><back>").expect("功能键行"),
        vec![Key::Esc, Key::Backspace]
    );
    let error = parse_line("nihao<space").expect_err("缺闭合要报错");
    assert!(error.contains("闭合"), "{error}");
    let error = parse_line("nihao!").expect_err("未知字符要报错");
    assert!(error.contains("看不懂"), "{error}");
    let error = parse_line("<ping>").expect_err("未知功能键要报错");
    assert!(error.contains("未知功能键"), "{error}");
}

#[test]
fn replay_types_and_commits() {
    let root = temp_root("types");
    let script = write_script(&root, "# 注释与空行被忽略\nnihao\n<space>\n");
    let out = run(&args(&script)).expect("回放应成功");
    assert!(out.contains("> nihao\n"), "{out}");
    assert!(out.contains("组合 nihao · 候选"), "{out}");
    assert!(out.contains("你好"), "{out}");
    assert!(out.contains("上屏 你好\n"), "{out}");
    assert!(out.ends_with("组合 (无)\n"), "{out}");
}

#[test]
fn replay_reports_line_numbers_on_bad_input() {
    let root = temp_root("badline");
    let script = write_script(&root, "nihao\n一下\n");
    let error = run(&args(&script)).expect_err("中文行要报错");
    assert!(error.contains("第 2 行"), "{error}");
}

#[test]
fn trigger_appears_and_fires_action() {
    let root = temp_root("trigger");
    let ext_root = root.join("extensions");
    ext_pack(&ext_root, "demo", "run", "运行一下");

    let script = write_script(&root, "nihao\n");
    let out = replay_with(
        &ReplayArgs {
            script: Some(script),
            config: None,
            triggers: vec![("nihao".into(), "demo.run".into())],
        },
        Some(&ext_root),
    )
    .expect("回放应成功");
    assert!(out.contains("运行一下"), "动作候选要出现:{out}");

    let script = write_script(&root, "nihao2\n");
    let out = replay_with(
        &ReplayArgs {
            script: Some(script),
            config: None,
            triggers: vec![("nihao".into(), "demo.run".into())],
        },
        Some(&ext_root),
    )
    .expect("回放应成功");
    assert!(out.contains("动作 demo.run"), "数字键要执行命令:{out}");
}

#[test]
fn config_triggers_load_and_flag_overrides() {
    let root = temp_root("config");
    let ext_root = root.join("extensions");
    ext_pack(&ext_root, "demo", "run", "运行一下");

    let config = root.join("config.toml");
    fs::write(&config, "[triggers]\nnihao = \"demo.missing\"\n").expect("写配置");
    let script = write_script(&root, "nihao\n");
    let out = replay_with(
        &ReplayArgs {
            script: Some(script.clone()),
            config: Some(config.clone()),
            triggers: Vec::new(),
        },
        Some(&ext_root),
    )
    .expect("回放应成功");
    assert!(
        !out.contains("运行一下"),
        "标题表里没有的命令不出动作候选:{out}"
    );

    let out = replay_with(
        &ReplayArgs {
            script: Some(script),
            config: Some(config),
            triggers: vec![("nihao".into(), "demo.run".into())],
        },
        Some(&ext_root),
    )
    .expect("回放应成功");
    assert!(out.contains("运行一下"), "命令行触发词要覆盖配置:{out}");
}

/// 确定性伪随机数,失败可复现。
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }

    fn word(&mut self, alphabet: &[char], max_len: usize) -> String {
        let len = 1 + self.below(max_len);
        (0..len)
            .map(|_| alphabet[self.below(alphabet.len())])
            .collect()
    }
}

/// 回放一份脚本,不碰调用方的扩展目录与配置。
fn replay_root(root: &Path, script: &str, triggers: Vec<(String, String)>) -> String {
    let path = write_script(root, script);
    replay_with(
        &ReplayArgs {
            script: Some(path),
            config: Some(root.join("absent.toml")),
            triggers,
        },
        None,
    )
    .expect("回放应成功")
}

/// 某一行末的候选快照:`  组合 <raw> · 候选 a / b / c`。
fn snapshot<'a>(out: &'a str, raw: &str) -> Option<Vec<&'a str>> {
    let prefix = format!("  组合 {raw} · 候选 ");
    let line = out.lines().find(|line| line.starts_with(&prefix))?;
    Some(line[prefix.len()..].split(" / ").collect())
}

#[test]
fn ascii_letters_keep_their_case_in_the_parser() {
    for c in ('a'..='z').chain('A'..='Z') {
        assert_eq!(
            parse_line(&c.to_string()),
            Ok(vec![Key::Letter(c)]),
            "字母 {c:?} 必须原样进"
        );
    }
    // 功能键名保持大小写不敏感——那是语法,不是字母。
    assert_eq!(parse_line("<SPACE>"), Ok(vec![Key::Space]));
    assert_eq!(parse_line("<Shift>"), Ok(vec![Key::Shift]));
    // 标点与数字不受影响。
    assert_eq!(
        parse_line(",.'/`;5"),
        Ok(vec![
            Key::Punct(','),
            Key::Punct('.'),
            Key::Punct('\''),
            Key::Punct('/'),
            Key::Punct('`'),
            Key::Punct(';'),
            Key::Digit(5),
        ])
    );
}

#[test]
fn uppercase_letters_commit_raw_then_the_letter_as_typed() {
    let root = temp_root("uppercase");
    let mut rng = Rng::new(0x0abc);
    let lower: Vec<char> = "nihao".chars().collect();
    let upper: Vec<char> = "ABCDEFGHIJKLMNOPQRSTUVWXYZ".chars().collect();
    for case in 0..12 {
        let raw = rng.word(&lower, 5);
        let up = upper[rng.below(upper.len())];
        let down = up.to_ascii_lowercase();

        // 大写:先原样上屏拼音,再上屏大写字母。
        let out = replay_root(&root, &format!("{raw}{up}\n"), Vec::new());
        assert!(
            out.contains(&format!("  上屏 {raw}\n")),
            "第 {case} 组:大写要先把组合原样落定:{out}"
        );
        assert!(
            out.contains(&format!("  上屏 {up}\n")),
            "第 {case} 组:上屏的是大写 {up},不是小写:{out}"
        );
        // 大写键落定后组合清空,不会留下内联拼音。
        assert!(out.ends_with("  组合 (无)\n"), "第 {case} 组:{out}");

        // 小写对照:同一个键换成小写只会并进组合,不会上屏大写字母。
        let out = replay_root(&root, &format!("{raw}{down}\n"), Vec::new());
        assert!(
            !out.contains(&format!("  上屏 {up}\n")),
            "第 {case} 组:小写 {down} 不该上屏大写:{out}"
        );
    }
    // 空闲时按大写是直通,不上屏也不起组合。
    let out = replay_root(&root, "AB\n", Vec::new());
    assert!(!out.contains("上屏"), "空闲时大写直通:{out}");
    assert!(out.ends_with("  组合 (无)\n"), "{out}");
}

#[test]
fn trigger_action_is_visible_on_the_last_key_and_dispatched_once() {
    let root = temp_root("trigger-gate");
    let ext_root = root.join("extensions");
    ext_pack(&ext_root, "demo", "run", "运行一下");
    let mut rng = Rng::new(0xac2c);
    let alphabet: Vec<char> = "nihao".chars().collect();
    let mut triggers = vec!["a".to_string(), "ni".to_string(), "nihao".to_string()];
    for _ in 0..8 {
        triggers.push(rng.word(&alphabet, 5));
    }
    let mut fired = 0;
    for trigger in &triggers {
        let path = write_script(&root, &format!("{trigger}\n"));
        let out = replay_with(
            &ReplayArgs {
                script: Some(path),
                config: Some(root.join("absent.toml")),
                triggers: vec![(trigger.clone(), "demo.run".into())],
            },
            Some(&ext_root),
        )
        .expect("回放应成功");
        // 触发词刚凑满的那一行末,动作候选就已经在快照里。
        let candidates =
            snapshot(&out, trigger).unwrap_or_else(|| panic!("{trigger}:末键就该有候选快照:{out}"));
        let slot = candidates
            .iter()
            .position(|candidate| *candidate == "运行一下")
            .unwrap_or_else(|| panic!("{trigger}:动作候选要立刻可见:{out}"))
            + 1;
        assert!(
            !out.contains("  动作 "),
            "{trigger}:还没按选词键,不该执行:{out}"
        );
        if slot > 9 {
            continue;
        }
        // 数字键选中动作候选:执行一次命令,不上屏任何文字。
        let out = replay_root_trigger(
            &root,
            &ext_root,
            &format!("{trigger}\n{slot}{slot}\n"),
            trigger,
        );
        assert_eq!(
            out.matches("  动作 demo.run\n").count(),
            1,
            "{trigger}:动作只执行一次(键再按一次也不再执行):{out}"
        );
        assert!(!out.contains("  上屏 "), "{trigger}:选动作不上屏文字:{out}");
        assert!(out.ends_with("  组合 (无)\n"), "{trigger}:{out}");
        fired += 1;
    }
    assert!(fired >= 5, "至少有一半触发词按到了动作候选:{fired}");
}

/// 带扩展目录与触发词跑一份脚本。
fn replay_root_trigger(root: &Path, ext_root: &Path, script: &str, trigger: &str) -> String {
    let path = write_script(root, script);
    replay_with(
        &ReplayArgs {
            script: Some(path),
            config: Some(root.join("absent.toml")),
            triggers: vec![(trigger.to_string(), "demo.run".into())],
        },
        Some(ext_root),
    )
    .expect("回放应成功")
}

#[test]
fn replay_is_deterministic_and_reports_one_snapshot_per_line() {
    let root = temp_root("deterministic");
    let mut rng = Rng::new(0x7e7e);
    let alphabet: Vec<char> = "nihao".chars().collect();
    let mut script = String::from("# 注释\nni\n");
    for _ in 0..6 {
        let word = rng.word(&alphabet, 4);
        script.push_str(&word);
        script.push('\n');
        script.push_str("<back><space>\n");
    }
    let first = replay_root(&root, &script, Vec::new());
    let second = replay_root(&root, &script, Vec::new());
    assert_eq!(first, second, "同一份脚本两次回放必须一样");
    let lines = script
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .count();
    assert_eq!(
        first.matches("  组合 ").count(),
        lines,
        "每个按键行末出一条状态行:\n{first}"
    );
}
