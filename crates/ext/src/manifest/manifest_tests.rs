use super::*;
use serde_json::json;

fn base() -> serde_json::Value {
    json!({
        "id": "my-pack",
        "name": "我的扩展",
        "version": "1.0.0",
        "api": 4,
        "wasm": "extension.wasm"
    })
}

fn shot_ocr() -> serde_json::Value {
    json!({
        "id": "shot-ocr",
        "name": "截图 OCR",
        "version": "0.1.0",
        "api": 4,
        "wasm": "extension.wasm",
        "activate": {
            "triggers": ["ocr"],
            "hotkeys": ["Ctrl+Alt+O"],
            "commands": [
                { "id": "run", "title": "截图并识别文字", "when": "any" }
            ]
        },
        "needs": ["capture", "ocr", "output"],
        "capabilities": ["screen-capture", "ocr"]
    })
}

fn parse(value: serde_json::Value) -> Result<Manifest, String> {
    Manifest::parse(value.to_string().as_bytes())
}

#[test]
fn parses_network_grant() {
    let mut value = base();
    value["needs"] = json!(["network"]);
    value["network"] = json!({ "allow": ["api.example.com", "dev.local:8080", "[::1]:8080"] });
    let manifest = parse(value).expect("联网清单应通过");
    let grant = manifest.network.expect("白名单要解析出来");
    assert_eq!(
        grant.allow,
        vec![
            "api.example.com".to_string(),
            "dev.local:8080".to_string(),
            "[::1]:8080".to_string()
        ]
    );
}

#[test]
fn network_needs_and_grant_come_together() {
    let mut value = base();
    value["needs"] = json!(["network"]);
    let error = parse(value).expect_err("声明 network 就要给白名单");
    assert!(error.contains("network.allow"), "{error}");

    let mut value = base();
    value["network"] = json!({ "allow": ["api.example.com"] });
    let error = parse(value).expect_err("白名单要配 network 服务");
    assert!(error.contains("needs 里要先有 network"), "{error}");
}

#[test]
fn network_allow_rejects_bad_entries() {
    let check = |entry: &str| {
        let mut value = base();
        value["needs"] = json!(["network"]);
        value["network"] = json!({ "allow": [entry] });
        parse(value).expect_err("坏条目要报错")
    };
    for entry in [
        "*",
        "*.example.com",
        "https://api.example.com",
        "api.example.com/x",
        "api.example.com:0",
        "api.example.com:99999",
        "api..example.com",
        "-api.example.com",
        "",
    ] {
        let error = check(entry);
        assert!(error.contains("白名单条目"), "{entry}: {error}");
    }
}

#[test]
fn network_allow_rejects_duplicates_and_overflow() {
    let mut value = base();
    value["needs"] = json!(["network"]);
    value["network"] = json!({ "allow": ["api.example.com", "API.example.com"] });
    let error = parse(value).expect_err("大小写重复要报错");
    assert!(error.contains("重复"), "{error}");

    let mut value = base();
    value["needs"] = json!(["network"]);
    let allow: Vec<String> = (0..33)
        .map(|index| format!("host{index}.example.com"))
        .collect();
    value["network"] = json!({ "allow": allow });
    let error = parse(value).expect_err("超过 32 条要报错");
    assert!(error.contains("32"), "{error}");
}

#[test]
fn parses_wasm_manifest() {
    let manifest = parse(shot_ocr()).expect("API 4 清单应通过");
    assert_eq!(manifest.wasm_main(), "extension.wasm");
    assert_eq!(
        manifest.needs,
        vec![Service::Capture, Service::Ocr, Service::Output]
    );
    assert_eq!(
        manifest.commands(),
        &[Command {
            id: "run".into(),
            title: "截图并识别文字".into(),
            when: When::Any,
        }]
    );
    let activate = manifest.activate().expect("激活声明");
    assert_eq!(activate.triggers, vec!["ocr"]);
    assert_eq!(activate.hotkeys, vec!["Ctrl+Alt+O"]);
}

#[test]
fn allows_no_activation() {
    let manifest = parse(base()).expect("纯外观包应通过");
    assert!(manifest.commands().is_empty());
}

#[test]
fn parses_appearance_pack() {
    let mut value = base();
    value["appearance"] = json!(true);
    let manifest = parse(value).expect("外观包应通过");
    assert!(manifest.is_appearance());
    assert!(manifest.commands().is_empty());
}

#[test]
fn rejects_non_bool_appearance() {
    let mut value = base();
    value["appearance"] = json!({ "api": 1 });
    assert!(parse(value).is_err());
}

#[test]
fn rejects_old_api() {
    // 旧版本与未来版本都不收:清单只认当前契约。
    for api in [1, 2, 3, 5] {
        let mut value = base();
        value["api"] = json!(api);
        assert!(parse(value).is_err(), "api={api}");
    }
}

#[test]
fn rejects_old_components() {
    for field in ["main", "logic", "panel"] {
        let mut value = base();
        value[field] = json!({ "api": 1 });
        assert!(parse(value).is_err(), "{field}");
    }
}

#[test]
fn rejects_missing_wasm() {
    let mut value = base();
    value.as_object_mut().expect("对象").remove("wasm");
    assert!(parse(value).is_err());
}

#[test]
fn rejects_bad_command() {
    for (id, title) in [("", "标题"), ("Run", "标题"), ("run", ""), ("run", "a\nb")] {
        let mut value = shot_ocr();
        value["activate"]["commands"] = json!([{ "id": id, "title": title }]);
        assert!(parse(value).is_err(), "{id:?} {title:?}");
    }
}

#[test]
fn rejects_duplicate_command() {
    let mut value = shot_ocr();
    value["activate"]["commands"] = json!([
        { "id": "run", "title": "一" },
        { "id": "run", "title": "二" }
    ]);
    assert!(parse(value).is_err());
}

#[test]
fn rejects_bad_trigger() {
    for trigger in ["", "a b", "a\nb", "x".repeat(33).as_str()] {
        let mut value = shot_ocr();
        value["activate"]["triggers"] = json!([trigger]);
        assert!(parse(value).is_err(), "{trigger:?}");
    }
}

#[test]
fn rejects_duplicate_trigger() {
    let mut value = shot_ocr();
    value["activate"]["triggers"] = json!(["ocr", "ocr"]);
    assert!(parse(value).is_err());
}

#[test]
fn rejects_empty_activation() {
    let mut value = shot_ocr();
    value["activate"] = json!({});
    assert!(parse(value).is_err());
}

#[test]
fn rejects_unknown_service() {
    let mut value = shot_ocr();
    value["needs"] = json!(["capture", "telepathy"]);
    assert!(parse(value).is_err());
}

#[test]
fn rejects_duplicate_service() {
    let mut value = shot_ocr();
    value["needs"] = json!(["capture", "capture"]);
    assert!(parse(value).is_err());
}

#[test]
fn rejects_unknown_capability() {
    let mut value = shot_ocr();
    value["capabilities"] = json!(["root"]);
    assert!(parse(value).is_err());
}

#[test]
fn rejects_duplicate_capability() {
    let mut value = shot_ocr();
    value["capabilities"] = json!(["ocr", "ocr"]);
    assert!(parse(value).is_err());
}

#[test]
fn rejects_bad_wasm_entry() {
    for wasm in [
        "../x.wasm",
        "a/b.wasm",
        ".hidden.wasm",
        "x.js",
        "x.wasm/",
        "x.WASM",
    ] {
        let mut value = base();
        value["wasm"] = json!(wasm);
        assert!(parse(value).is_err(), "{wasm:?}");
    }
}

#[test]
fn rejects_unknown_field() {
    let mut value = base();
    value["extra"] = json!(true);
    assert!(parse(value).is_err());
}

#[test]
fn rejects_bad_id() {
    let long = "a".repeat(49);
    for id in ["", "A", "-a", "_a", "a/b", "a b", long.as_str()] {
        let mut value = base();
        value["id"] = json!(id);
        assert!(parse(value).is_err(), "{id:?}");
    }
}

#[test]
fn rejects_bad_name() {
    let long = "a".repeat(81);
    for name in ["", "   ", "a\nb", long.as_str()] {
        let mut value = base();
        value["name"] = json!(name);
        assert!(parse(value).is_err(), "{name:?}");
    }
}

#[test]
fn rejects_bad_version() {
    let long = "a".repeat(33);
    for version in ["", "-1", "1 0", long.as_str()] {
        let mut value = base();
        value["version"] = json!(version);
        assert!(parse(value).is_err(), "{version:?}");
    }
}

#[test]
fn rejects_net_service() {
    // v1 没有扩展网络:清单声明 net 服务直接加载失败。
    let mut value = shot_ocr();
    value["needs"] = json!(["capture", "net"]);
    assert!(parse(value).is_err());
}

#[test]
fn parses_native_manifest() {
    let mut value = shot_ocr();
    value["kind"] = json!("native");
    value["exe"] = json!("ppocr.exe");
    value.as_object_mut().unwrap().remove("wasm");
    value.as_object_mut().unwrap().remove("activate");
    value["needs"] = json!([]);
    let manifest = parse(value).expect("原生清单应通过");
    assert!(manifest.is_native());
    assert_eq!(manifest.payload_file(), "ppocr.exe");
}

#[test]
fn native_manifest_may_subscribe_to_candidate_state() {
    let mut value = shot_ocr();
    value["kind"] = json!("native");
    value["exe"] = json!("overlay.exe");
    value.as_object_mut().unwrap().remove("wasm");
    value.as_object_mut().unwrap().remove("activate");
    value["needs"] = json!([]);
    value["events"] = json!(["candidate-state"]);
    let manifest = parse(value).expect("原生扩展可以订阅候选窗事件");
    assert!(manifest.subscribes(Event::CandidateState));
    assert!(!manifest.may_read_candidate_text());
}

#[test]
fn wasm_manifest_cannot_subscribe_to_events() {
    let mut value = shot_ocr();
    value["events"] = json!(["candidate-state"]);
    assert!(parse(value).is_err());
}

#[test]
fn rejects_bad_native_manifests() {
    // native 还声明 wasm 模块。
    let mut value = shot_ocr();
    value["kind"] = json!("native");
    value["exe"] = json!("ppocr.exe");
    assert!(parse(value).is_err());

    // native 声明 activate。
    let mut value = shot_ocr();
    value["kind"] = json!("native");
    value["exe"] = json!("ppocr.exe");
    value.as_object_mut().unwrap().remove("wasm");
    value["activate"] = json!({"commands":[{"id":"run","title":"跑"}]});
    assert!(parse(value).is_err());

    // native 声明 needs。
    let mut value = shot_ocr();
    value["kind"] = json!("native");
    value["exe"] = json!("ppocr.exe");
    value.as_object_mut().unwrap().remove("wasm");
    value["needs"] = json!(["capture"]);
    assert!(parse(value).is_err());

    // native 缺 exe。
    let mut value = shot_ocr();
    value["kind"] = json!("native");
    value.as_object_mut().unwrap().remove("wasm");
    assert!(parse(value).is_err());

    // wasm 清单声明 exe。
    let mut value = shot_ocr();
    value["exe"] = json!("ppocr.exe");
    assert!(parse(value).is_err());
}

#[test]
fn rejects_oversized_manifest() {
    let text = "x".repeat(MAX_MANIFEST_BYTES + 1);
    assert!(Manifest::parse(text.as_bytes()).is_err());
}

#[test]
fn parses_engine_flag() {
    let mut value = base();
    value["engine"] = json!(true);
    let manifest = parse(value).expect("引擎声明应通过");
    assert!(manifest.engine);
}

#[test]
fn native_manifest_cannot_declare_engine() {
    let mut value = shot_ocr();
    value["kind"] = json!("native");
    value["exe"] = json!("ppocr.exe");
    value.as_object_mut().unwrap().remove("wasm");
    value["engine"] = json!(true);
    assert!(parse(value).is_err());
}

#[test]
fn parses_declarative_settings() {
    let mut value = shot_ocr();
    value["settings"] = json!([
        {
            "key": "notify",
            "title": "完成后通知",
            "detail": "识别完成弹系统通知",
            "type": "toggle",
            "default": true
        },
        {
            "key": "quality",
            "title": "识别质量",
            "type": "choice",
            "options": ["fast", "high"],
            "default": "high"
        }
    ]);
    let manifest = parse(value).expect("声明式设置应通过");
    let notify = &manifest.settings[0];
    assert!(notify.is_toggle());
    assert_eq!(
        notify.resolve(None),
        SettingValue::Bool(true),
        "缺省用清单默认值"
    );
    assert_eq!(
        notify.resolve(Some(&json!(false))),
        SettingValue::Bool(false)
    );
    assert_eq!(
        notify.resolve(Some(&json!("yes"))),
        SettingValue::Bool(true),
        "类型不符退回默认值"
    );
    let quality = &manifest.settings[1];
    assert_eq!(quality.default_value(), SettingValue::Text("high".into()));
    assert_eq!(
        quality.resolve(Some(&json!("ultra"))),
        SettingValue::Text("high".into()),
        "选项外的值退回默认值"
    );
    assert!(quality.accepts(&json!("fast")));
    assert!(!quality.accepts(&json!("ultra")));
    assert!(!quality.accepts(&json!(1)));
}

#[test]
fn parses_secure_text_setting() {
    let mut value = shot_ocr();
    value["settings"] = json!([
        {
            "key": "api_key",
            "title": "API 密钥",
            "detail": "只保存在本机",
            "type": "secureText"
        }
    ]);
    let manifest = parse(value).expect("密钥设置应通过");
    let setting = &manifest.settings[0];
    assert!(setting.is_secret());
    assert_eq!(setting.default_value(), SettingValue::Text(String::new()));
    assert!(setting.accepts(&json!("sk-test")));
    assert!(!setting.accepts(&json!(true)));
    assert!(!setting.accepts(&json!("line\nbreak")));
}

#[test]
fn rejects_bad_settings() {
    let value = shot_ocr();
    let check = |setting: serde_json::Value| {
        let mut value = value.clone();
        value["settings"] = json!([setting]);
        assert!(parse(value).is_err());
    };
    check(json!({"key": "Bad Key", "title": "x", "type": "toggle"}));
    check(json!({"key": "ok", "title": "", "type": "toggle"}));
    check(json!({"key": "ok", "title": "x", "type": "switch"}));
    check(json!({"key": "ok", "title": "x", "type": "toggle", "options": ["a"]}));
    check(json!({"key": "ok", "title": "x", "type": "choice", "options": []}));
    check(json!({"key": "ok", "title": "x", "type": "choice", "options": ["a"], "default": "b"}));
    check(json!({"key": "ok", "title": "x", "type": "choice", "options": ["a", "a"]}));
    check(json!({"key": "ok", "title": "x", "type": "toggle", "extra": 1}));
    let mut value = shot_ocr();
    value["settings"] = json!([
        {"key": "same", "title": "一", "type": "toggle"},
        {"key": "same", "title": "二", "type": "toggle"}
    ]);
    assert!(parse(value).is_err());
}

#[test]
fn category_is_optional_and_closed() {
    let plain = parse(base()).expect("缺省类别的清单合法");
    assert_eq!(plain.category, None);
    let mut value = base();
    value["category"] = json!("skin");
    assert_eq!(
        parse(value).expect("皮肤类别合法").category,
        Some(Category::Skin)
    );
    let mut value = base();
    value["category"] = json!("font");
    assert!(parse(value).is_err(), "未知类别必须拒绝");
}

/// 服务元数据表是唯一来源:顺序、名字、文案、权限与方法都与枚举一致。
#[test]
fn service_metadata_table_matches_enum() {
    assert_eq!(SERVICE_META.len(), Service::ALL.len());
    for (index, meta) in SERVICE_META.iter().enumerate() {
        assert_eq!(meta.service as usize, index, "表顺序与枚举不一致");
        assert_eq!(Service::ALL[index], meta.service);
        assert_eq!(meta.service.key(), meta.key);
        assert_eq!(meta.service.title(), meta.title);
        assert_eq!(meta.service.permission(), meta.permission);
        assert_eq!(meta.service.methods(), meta.methods);
        assert!(!meta.methods.is_empty(), "{} 没有开放方法", meta.key);
    }
}

#[test]
fn shuangpin_is_a_permissionless_data_package() {
    let raw = include_bytes!("../../../../extensions/shuangpin/manifest.json");
    let manifest = Manifest::parse(raw).unwrap();
    assert_eq!(manifest.kind, Kind::Shuangpin);
    assert_eq!(manifest.payload_file(), "layouts.json");
    assert!(consent::consent_items(&manifest).is_empty());
    for (key, value) in [
        ("wasm", json!("extension.wasm")),
        ("exe", json!("guest.exe")),
        ("needs", json!(["output"])),
        ("capabilities", json!(["clipboard"])),
        ("id", json!("other")),
    ] {
        let mut changed: serde_json::Value = serde_json::from_slice(raw).unwrap();
        changed[key] = value;
        assert!(Manifest::parse(&serde_json::to_vec(&changed).unwrap()).is_err());
    }
}
