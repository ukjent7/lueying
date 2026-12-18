use super::*;
use std::path::PathBuf;

fn temp(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("lueying-config-unit-{}-{name}", std::process::id()))
}

fn load_text(_name: &str, text: &str) -> AppConfig {
    let mut merged = AppConfig::default();
    let mut issues = Vec::new();
    let file: crate::config_file::FileConfig = toml::from_str(text).expect("解析 TOML");
    crate::config_file::apply(&mut merged, file, "config.toml", &mut issues);
    merged
}

#[test]
fn save_preserves_a_malformed_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = "page_size = [\n";
    std::fs::write(&path, original).unwrap();
    let before = AppConfig::default();
    let after = AppConfig {
        page_size: 7,
        ..before.clone()
    };
    assert!(save(&path, &before, &after).is_err());
    assert_eq!(std::fs::read_to_string(path).unwrap(), original);
}

#[test]
fn extensions_key_accepts_valid_id() {
    let cfg = load_text("valid", "extensions = [\"my-pack_1\"]\n");
    assert_eq!(cfg.extensions, vec!["my-pack_1"]);
}

#[test]
fn extensions_key_off_values_disable() {
    let cfg = load_text("off", "extensions = []\n");
    assert!(cfg.extensions.is_empty());
}

#[test]
fn extensions_key_rejects_paths_and_bad_ids() {
    let long = "a".repeat(49);
    let bad = [
        "../evil",
        "My-Pack",
        "-pack",
        "_pack",
        "pack/child",
        "pack\\child",
        long.as_str(),
    ];
    for (index, value) in bad.into_iter().enumerate() {
        let cfg = load_text(
            &format!("bad-{index}"),
            &format!("extensions = [{}]\n", toml_string(value)),
        );
        assert!(cfg.extensions.is_empty(), "{value:?}");
    }
}

#[test]
fn extensions_key_keeps_order_and_skips_bad_items() {
    let cfg = load_text(
        "list",
        "extensions = [\"shot-ocr\", \"clipboard-history\", \"../evil\", \"shot-ocr\"]\n",
    );
    assert_eq!(cfg.extensions, vec!["shot-ocr", "clipboard-history"]);
}

#[test]
fn bindings_key_skips_empty_items() {
    let cfg = load_text(
        "bind",
        "[bindings]\n\"Ctrl+Alt+O\" = \"shot.run\"\n\"Ctrl+Shift+L\" = \"clip.search\"\n\"\" = \"empty\"\n",
    );
    assert_eq!(
        cfg.bindings,
        vec![
            ("Ctrl+Alt+O".to_string(), "shot.run".to_string()),
            ("Ctrl+Shift+L".to_string(), "clip.search".to_string()),
        ]
    );
}

#[test]
fn triggers_key_normalizes_and_skips_bad_items() {
    let cfg = load_text(
        "trigger",
        "[triggers]\nBC = \"shot.run\"\nSJ = \"date.now\"\n\"中文\" = \"x\"\n\"\" = \"empty\"\n",
    );
    assert_eq!(
        cfg.triggers,
        vec![
            ("bc".to_string(), "shot.run".to_string()),
            ("sj".to_string(), "date.now".to_string()),
        ]
    );
}

#[test]
fn valid_script_id_boundaries() {
    assert!(valid_script_id("a"));
    assert!(valid_script_id("0"));
    assert!(valid_script_id("a-b_c9"));
    assert!(valid_script_id(&"a".repeat(48)));
    assert!(!valid_script_id(""));
    assert!(!valid_script_id("A"));
    assert!(!valid_script_id("-a"));
    assert!(!valid_script_id("_a"));
    assert!(!valid_script_id("a b"));
    assert!(!valid_script_id(&"a".repeat(49)));
}

#[test]
fn ocr_engine_uses_current_names() {
    assert_eq!(load_text("ocr-default", "").ocr_backend, OcrBackend::System);
    assert_eq!(
        load_text("ocr-ppocr", "ocr_engine = \"ppocr\"\n").ocr_backend,
        OcrBackend::Ppocr
    );
    for value in ["pp-ocr", "paddle", "magic"] {
        assert_eq!(OcrBackend::parse(value), None);
    }
}

#[test]
fn ppocr_dir_requires_all_five_files() {
    let dir = temp("ppocr-dir");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建目录");
    let files = [
        "manifest.json",
        "ppocr.exe",
        "det.onnx",
        "rec.onnx",
        "dict.txt",
    ];
    for (index, name) in files.iter().enumerate() {
        std::fs::write(dir.join(name), b"x").unwrap();
        assert_eq!(ppocr_complete(&dir), index == files.len() - 1, "{name}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_keeps_extensions_and_round_trips() {
    let path = temp("roundtrip.toml");
    let cfg = AppConfig {
        extensions: vec!["first".to_string(), "second".to_string()],
        triggers: vec![("bc".to_string(), "shot.run".to_string())],
        ocr_backend: OcrBackend::Ppocr,
        ..AppConfig::default()
    };
    save(&path, &AppConfig::default(), &cfg).expect("写配置");
    let text = std::fs::read_to_string(&path).expect("读配置");
    let loaded = load(&path);
    let _ = std::fs::remove_file(&path);
    assert!(text.contains("extensions"), "{text}");
    assert!(
        text.contains("\"first\"") && text.contains("\"second\""),
        "{text}"
    );
    assert!(text.contains("bc = \"shot.run\""), "{text}");
    assert!(text.contains("ocr_engine = \"ppocr\""), "{text}");
    assert_eq!(
        loaded.triggers,
        vec![("bc".to_string(), "shot.run".to_string())]
    );
    assert_eq!(loaded.extensions, vec!["first", "second"]);
    assert_eq!(loaded.ocr_backend, OcrBackend::Ppocr);
}

/// 设置窗读入之后服务端切了中文标点并落盘;设置窗拿着旧副本只改页大小再存。
/// 服务端的改动必须保留,设置窗的改动必须写进去。
#[test]
fn save_keeps_keys_written_by_the_other_side() {
    let path = temp("merge-concurrent.toml");
    let read = AppConfig::default();
    let server = AppConfig {
        chinese_punct: false,
        ..read.clone()
    };
    save(&path, &read, &server).expect("服务端写入");
    let settings = AppConfig {
        page_size: 7,
        ..read.clone()
    };
    save(&path, &read, &settings).expect("设置窗写入");
    let text = std::fs::read_to_string(&path).expect("读配置");
    let _ = std::fs::remove_file(&path);
    let disk: toml::Table = text.parse().expect("解析配置");
    assert_eq!(disk["chinese_punct"].as_bool(), Some(false), "{text}");
    assert_eq!(disk["page_size"].as_integer(), Some(7), "{text}");
}

/// 编辑清掉的键要从磁盘上删除,未动的键原样留着。
#[test]
fn save_removes_keys_the_edit_cleared() {
    let path = temp("merge-clear.toml");
    let placed = AppConfig {
        toolbar_pos: Some((10, 20)),
        page_size: 7,
        ..AppConfig::default()
    };
    save(&path, &AppConfig::default(), &placed).expect("写位置");
    let cleared = AppConfig {
        toolbar_pos: None,
        ..placed.clone()
    };
    save(&path, &placed, &cleared).expect("清位置");
    let text = std::fs::read_to_string(&path).expect("读配置");
    let _ = std::fs::remove_file(&path);
    let disk: toml::Table = text.parse().expect("解析配置");
    assert!(!disk.contains_key("toolbar_x"), "{text}");
    assert!(!disk.contains_key("toolbar_y"), "{text}");
    assert_eq!(disk["page_size"].as_integer(), Some(7), "{text}");
}

#[test]
fn toml_schema_merges_core_apps_and_extension_namespace() {
    let text = r#"
page_size = 9
ui_accent = "青"
extensions = ["shot-ocr", "../evil", "shot-ocr"]
[bindings]
"Ctrl+Alt+O" = "shot.run"
[triggers]
BC = "shot.run"
[ext.shot-ocr]
model = "ppocr"
limit = 3
"#;
    let mut cfg = AppConfig::default();
    let mut issues = Vec::new();
    let file: crate::config_file::FileConfig = toml::from_str(text).expect("解析 TOML");
    crate::config_file::apply(&mut cfg, file, "config.toml", &mut issues);
    assert_eq!(cfg.page_size, 9);
    assert_eq!(cfg.ui_accent, 1);
    assert_eq!(cfg.extensions, vec!["shot-ocr"]);
    assert_eq!(
        cfg.bindings,
        vec![("Ctrl+Alt+O".to_string(), "shot.run".to_string())]
    );
    assert_eq!(
        cfg.triggers,
        vec![("bc".to_string(), "shot.run".to_string())]
    );
    assert_eq!(
        cfg.ext_settings["shot-ocr"]["model"],
        serde_json::Value::String("ppocr".into())
    );
    assert!(issues.iter().any(|issue| issue.message.contains("../evil")));
}

#[test]
fn toml_schema_reports_unknown_keys_without_ignoring_current_settings() {
    let file = toml::from_str("unrecognized = 1\npage_size = 7").unwrap();
    let mut cfg = AppConfig::default();
    let mut issues = Vec::new();
    crate::config_file::apply(&mut cfg, file, "config.toml", &mut issues);
    assert_eq!(cfg.page_size, 7);
    assert_eq!(issues.len(), 1);
    assert!(issues[0].message.contains("unrecognized"));
    assert!(toml::from_str::<crate::config_file::FileConfig>("page_size = \"big\"").is_err());
}

#[test]
fn candidate_width_and_scale_survive_save_and_preserve_the_legacy_font() {
    let path = temp("candidate-layout.toml");
    std::fs::write(&path, "ui_font = 'large'\n").unwrap();
    let before = load(&path);
    assert_eq!(before.candidate_scale(), UiFont::Large.factor());
    assert_eq!(before.ui_candidate_width, lueying_render::panel::STRIP_W);

    let after = AppConfig {
        ui_candidate_width: lueying_render::panel::PANEL_WIDTH_MAX,
        ui_candidate_scale: Some(CANDIDATE_SCALE_MIN),
        ..before.clone()
    };
    save(&path, &before, &after).unwrap();
    let loaded = load(&path);
    assert_eq!(loaded.ui_font, UiFont::Large);
    assert_eq!(loaded.candidate_scale(), CANDIDATE_SCALE_MIN);
    assert_eq!(loaded.ui_candidate_width, after.ui_candidate_width);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn apps_toml_lowercases_hosts_and_skips_nodes() {
    let text = r#"
["NotePad.exe"]
punct = false
learning = true
["other.exe"]
learning = false
"#;
    let layers = crate::config_file::apps_from_toml(text).expect("解析 apps.toml");
    let config = AppConfig {
        apps: layers
            .into_iter()
            .map(|(host, layer)| (host, layer.into()))
            .collect(),
        ..AppConfig::default()
    };
    assert_eq!(
        config.app_override("notepad.exe"),
        AppOverride {
            punct: Some(false),
            learning: Some(true),
        }
    );
}

/// 只有用户配置文件里真的写了 `update_channel` 才算显式选择;
/// 缺省值不阻止预发布版自动走测试渠道。
#[test]
fn update_channel_explicit_only_when_written_by_user() {
    let implicit = load_text("channel-implicit", "");
    assert!(!implicit.update_channel_explicit);
    assert_eq!(implicit.update_channel, Channel::Stable);

    let stable = load_text("channel-stable", "update_channel = \"stable\"\n");
    assert!(stable.update_channel_explicit);
    assert_eq!(stable.update_channel, Channel::Stable);

    let beta = load_text("channel-beta", "update_channel = \"beta\"\n");
    assert!(beta.update_channel_explicit);
    assert_eq!(beta.update_channel, Channel::Beta);

    // 非法值记 issue,不冒充用户选择。
    let invalid = load_text("channel-invalid", "update_channel = \"nightly\"\n");
    assert!(!invalid.update_channel_explicit);
    assert_eq!(invalid.update_channel, Channel::Stable);
}

/// T17：老配置没有 `[long_term_memory]` 时默认开启本地三阶，
/// 但跨域自动晋升仍保持关闭。
#[test]
fn long_term_memory_defaults_on_when_keys_are_absent() {
    let cfg = load_text("ltm-default", "");
    assert_eq!(cfg.long_term_memory, LongTermMemoryConfig::default());
    assert!(cfg.long_term_memory.expose);
    assert!(cfg.long_term_memory.word_level);
    assert!(cfg.long_term_memory.transitions);
    assert!(cfg.long_term_memory.constructed_phrases);
    assert!(!cfg.long_term_memory.domain_auto_promotion);
    let engine = cfg.engine();
    assert!(engine.expose_new_memory);
    assert_eq!(
        engine.long_term_rollout,
        lueying_core::LongTermMemoryRollout::full_local()
    );
    // 默认值不写出新键，老文件在保存其它设置后保持原样。
    let table = crate::config_file::table(&AppConfig::default()).expect("序列化默认配置");
    assert!(!table.contains_key("long_term_memory"));
}

/// T17：只写总闸门就能一键关闭，且其余子项与默认值一起完整往返。
#[test]
fn long_term_memory_expose_false_is_a_single_switch_and_round_trips() {
    let cfg = load_text("ltm-off", "[long_term_memory]\nexpose = false\n");
    assert!(!cfg.long_term_memory.expose);
    assert!(cfg.long_term_memory.word_level);
    assert!(cfg.long_term_memory.transitions);
    assert!(cfg.long_term_memory.constructed_phrases);
    assert!(!cfg.long_term_memory.domain_auto_promotion);
    assert!(!cfg.long_term_memory.is_default());
    let engine = cfg.engine();
    assert!(!engine.expose_new_memory);
    assert!(engine.long_term_rollout.is_enabled());

    let table = crate::config_file::table(&cfg).expect("序列化配置");
    let saved = table["long_term_memory"]
        .as_table()
        .expect("long_term_memory 必须仍是表");
    assert_eq!(saved["expose"].as_bool(), Some(false));
    assert_eq!(saved["word_level"].as_bool(), Some(true));
    assert_eq!(saved["constructed_phrases"].as_bool(), Some(true));
    assert_eq!(saved["domain_auto_promotion"].as_bool(), Some(false));

    let path = temp("ltm-off-roundtrip.toml");
    save(&path, &AppConfig::default(), &cfg).expect("写配置");
    let loaded = load(&path);
    let _ = std::fs::remove_file(&path);
    assert_eq!(loaded.long_term_memory, cfg.long_term_memory);
}

/// T17：只覆盖一个子项时，其余本地阶段保持默认开启。
#[test]
fn long_term_memory_partial_override_keeps_other_stages_on() {
    let cfg = load_text(
        "ltm-partial",
        "[long_term_memory]\nconstructed_phrases = false\n",
    );
    assert!(cfg.long_term_memory.expose);
    assert!(cfg.long_term_memory.word_level);
    assert!(cfg.long_term_memory.transitions);
    assert!(!cfg.long_term_memory.constructed_phrases);
    assert!(!cfg.long_term_memory.domain_auto_promotion);
    assert_eq!(
        cfg.engine().long_term_rollout,
        lueying_core::LongTermMemoryRollout::word_and_transitions()
    );
}

/// 显式全关的便捷值不启用任何读取或分级收益。
#[test]
fn long_term_memory_disabled_turns_everything_off() {
    let disabled = LongTermMemoryConfig::disabled();
    assert!(!disabled.expose);
    assert!(!disabled.rollout().is_enabled());
}

/// TOML 基本字符串转义,测试里嵌任意值用。
fn toml_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}
