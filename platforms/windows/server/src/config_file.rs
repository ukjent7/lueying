//! `config.toml` 的 schema、合并与渲染。
//!
//! 分层顺序是默认值(代码)→ 用户 `config.toml` → 按应用 `apps.toml`
//! → 扩展命名空间 `[ext.<id>]`。未知键与值域错误
//! 收集成 [`ConfigIssue`],设置页与日志按层展示,坏值不阻断其余配置。

use std::collections::BTreeMap;

use lueying_core::schemes::SchemeId;
use lueying_render::panel::{PANEL_WIDTH_MAX, PANEL_WIDTH_MIN};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{
    AppConfig, AppOverride, CANDIDATE_SCALE_MAX, CANDIDATE_SCALE_MIN, Channel, ConfigIssue,
    LongTermMemoryConfig, OcrBackend, PAGE_SIZE_MAX, PAGE_SIZE_MIN, Region, UiFont, UiLayout,
    UiMaterial, accent_by_name, valid_script_id,
};

/// 用户配置文件 schema。字段都是可选层,合并时只覆盖写了的项。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct FileConfig {
    pub page_size: Option<usize>,
    pub chinese_punct: Option<bool>,
    pub toolbar_scale: Option<f32>,
    pub toolbar_x: Option<i32>,
    pub toolbar_y: Option<i32>,
    pub shift_toggle: Option<bool>,
    pub traditional: Option<bool>,
    pub traditional_region: Option<String>,
    pub scheme: Option<String>,
    pub aux_code: Option<bool>,
    pub typing_log: Option<bool>,
    pub predict: Option<bool>,
    pub ui_layout: Option<String>,
    pub ui_material: Option<String>,
    pub ui_glass_frost: Option<f32>,
    pub ui_font: Option<String>,
    pub ui_candidate_scale: Option<f32>,
    pub ui_candidate_width: Option<f32>,
    pub ui_accent: Option<AccentValue>,
    pub effects: Option<bool>,
    pub extensions: Option<Vec<String>>,
    pub bindings: Option<BTreeMap<String, String>>,
    pub triggers: Option<BTreeMap<String, String>>,
    pub ocr_engine: Option<String>,
    pub update_channel: Option<String>,
    /// 长期记忆分级开关;老配置没有这一节时启用本地三阶(跨域晋升仍关闭)。
    pub long_term_memory: Option<LongTermMemoryConfig>,
    /// 扩展命名空间:`[ext.<id>]` 下的自由键值。
    pub ext: Option<BTreeMap<String, BTreeMap<String, Value>>>,
    #[serde(flatten)]
    pub unknown: BTreeMap<String, toml::Value>,
}

/// `ui_accent` 接受下标或颜色名。
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum AccentValue {
    Index(usize),
    Name(String),
}

/// 按应用层:apps.toml 里每个 exe 一节。
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct AppLayer {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub punct: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub learning: Option<bool>,
}

impl From<AppLayer> for AppOverride {
    fn from(layer: AppLayer) -> Self {
        Self {
            punct: layer.punct,
            learning: layer.learning,
        }
    }
}

/// 把一层配置合并进运行时配置。坏值记一条 issue,继续读其余键。
pub fn apply(
    cfg: &mut AppConfig,
    file: FileConfig,
    layer: &'static str,
    issues: &mut Vec<ConfigIssue>,
) {
    let mut note = |message: String| issues.push(ConfigIssue::new(layer, message));

    for key in file.unknown.keys() {
        note(format!("未知配置键 {key}"));
    }
    if let Some(size) = file.page_size {
        if (PAGE_SIZE_MIN..=PAGE_SIZE_MAX).contains(&size) {
            cfg.page_size = size;
        } else {
            note(format!("page_size={size} 超出 3–9,已忽略"));
        }
    }
    if let Some(on) = file.chinese_punct {
        cfg.chinese_punct = on;
    }
    if let Some(scale) = file.toolbar_scale {
        cfg.toolbar_scale = lueying_render::toolbar::clamp_scale(scale);
    }
    if let (Some(x), Some(y)) = (file.toolbar_x, file.toolbar_y) {
        cfg.toolbar_pos = Some((x, y));
    }
    if let Some(on) = file.shift_toggle {
        cfg.shift_toggle = on;
    }
    if let Some(on) = file.typing_log {
        cfg.typing_log = on;
    }
    if let Some(on) = file.traditional {
        cfg.traditional = on;
    }
    if let Some(value) = file.traditional_region {
        match Region::parse(&value) {
            Some(region) => cfg.region = region,
            None => note(format!("traditional_region={value} 不合法")),
        }
    }
    if let Some(value) = file.scheme {
        match scheme(&value) {
            Some(scheme) => cfg.scheme = scheme,
            None => note(format!("scheme={value} 不合法")),
        }
    }
    if let Some(on) = file.aux_code {
        cfg.aux = on;
    }
    if let Some(on) = file.predict {
        cfg.predict = on;
    }
    if let Some(value) = file.ui_layout {
        match UiLayout::parse(&value) {
            Some(layout) => cfg.ui_layout = layout,
            None => note(format!("ui_layout={value} 不合法")),
        }
    }
    if let Some(value) = file.ui_material {
        match UiMaterial::parse(&value) {
            Some(material) => cfg.ui_material = material,
            None => note(format!("ui_material={value} 不合法")),
        }
    }
    if let Some(value) = file.ui_glass_frost {
        cfg.ui_glass_frost = value.clamp(0.0, 1.0);
    }
    if let Some(value) = file.ui_font {
        match UiFont::parse(&value) {
            Some(font) => cfg.ui_font = font,
            None => note(format!("ui_font={value} 不合法")),
        }
    }
    if let Some(scale) = file.ui_candidate_scale {
        if (CANDIDATE_SCALE_MIN..=CANDIDATE_SCALE_MAX).contains(&scale) {
            cfg.ui_candidate_scale = Some(scale);
        } else {
            note(format!("ui_candidate_scale={scale} 超出候选大小范围"));
        }
    }
    if let Some(width) = file.ui_candidate_width {
        if (PANEL_WIDTH_MIN..=PANEL_WIDTH_MAX).contains(&width) {
            cfg.ui_candidate_width = width;
        } else {
            note(format!("ui_candidate_width={width} 超出候选条长度范围"));
        }
    }
    if let Some(value) = file.ui_accent {
        match value {
            AccentValue::Index(index) => cfg.ui_accent = index,
            AccentValue::Name(name) => match accent_by_name(&name) {
                Some(index) => cfg.ui_accent = index,
                None => note(format!("ui_accent={name} 不是已知颜色")),
            },
        }
    }
    if let Some(on) = file.effects {
        cfg.effects = on;
    }
    if let Some(list) = file.extensions {
        let mut out = Vec::new();
        for item in list {
            let id = item.trim();
            if valid_script_id(id) {
                if !out.iter().any(|existing| existing == id) {
                    out.push(id.to_string());
                }
            } else {
                note(format!("extensions 里的 {id:?} 不是合法扩展 id"));
            }
        }
        cfg.extensions = out;
    }
    if let Some(map) = file.bindings {
        let mut out = Vec::new();
        for (combo, command) in map {
            let (combo, command) = (combo.trim(), command.trim());
            if combo.is_empty() || command.is_empty() {
                note("bindings 里有空组合或空命令,已忽略".to_string());
                continue;
            }
            if out.iter().any(|(existing, _)| existing == combo) {
                note(format!("bindings 里 {combo} 重复,保留第一条"));
                continue;
            }
            out.push((combo.to_string(), command.to_string()));
        }
        cfg.bindings = out;
    }
    if let Some(map) = file.triggers {
        let mut out: Vec<(String, String)> = Vec::new();
        for (trigger, command) in map {
            let trigger = trigger.trim().to_ascii_lowercase();
            let command = command.trim();
            if trigger.is_empty()
                || command.is_empty()
                || !trigger.bytes().all(|b| b.is_ascii_lowercase())
            {
                note(format!("triggers 里的 {trigger:?} 不合法,已忽略"));
                continue;
            }
            if out.iter().any(|(existing, _)| existing == &trigger) {
                note(format!("triggers 里 {trigger} 重复,保留第一条"));
                continue;
            }
            out.push((trigger, command.to_string()));
        }
        cfg.triggers = out;
    }
    if let Some(value) = file.ocr_engine {
        match OcrBackend::parse(&value) {
            Some(backend) => cfg.ocr_backend = backend,
            None => note(format!("ocr_engine={value} 不合法")),
        }
    }
    if let Some(value) = file.update_channel {
        match Channel::parse(&value) {
            Some(channel) => {
                cfg.update_channel = channel;
                // 显式写下的选择优先于「预发布版默认走测试渠道」。
                cfg.update_channel_explicit = true;
            }
            None => note(format!("update_channel={value} 不合法")),
        }
    }
    if let Some(long_term_memory) = file.long_term_memory {
        cfg.long_term_memory = long_term_memory;
    }
    if let Some(ext) = file.ext {
        for (id, table) in ext {
            if !valid_script_id(&id) {
                note(format!("[ext.{id}] 不是合法扩展 id"));
                continue;
            }
            if table.len() > 64 {
                note(format!("[ext.{id}] 超过 64 个键,已忽略"));
                continue;
            }
            let mut target = BTreeMap::new();
            for (key, value) in table {
                if !valid_setting_key(&key) {
                    note(format!("[ext] 里的键 {key:?} 不合法,已忽略"));
                    continue;
                }
                if value.is_null() {
                    note(format!("[ext] 的 {key} 不能是 null"));
                    continue;
                }
                target.insert(key, value);
            }
            if !target.is_empty() {
                cfg.ext_settings.insert(id, target);
            }
        }
    }
}

/// 方案名;与 `SchemeId::parse` 的别名保持一致,但未知值返回 None。
fn scheme(value: &str) -> Option<SchemeId> {
    match value.trim().to_ascii_lowercase().as_str() {
        "full" | "quanpin" => Some(SchemeId::Full),
        "xiaohe" | "flypy" => Some(SchemeId::Xiaohe),
        "ziranma" | "zrm" => Some(SchemeId::Ziranma),
        "mspy" | "microsoft" => Some(SchemeId::Mspy),
        "sogou" => Some(SchemeId::Sogou),
        _ => None,
    }
}

/// 扩展命名空间里的键:与清单的 key 规则一致,稳定且能安全写进 TOML。
pub fn valid_setting_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && key.len() <= 48
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// 读取 apps.toml;坏文件返回错误,由调用方记 issue。
pub fn apps_from_toml(text: &str) -> Result<BTreeMap<String, AppLayer>, String> {
    let layers: BTreeMap<String, AppLayer> =
        toml::from_str(text).map_err(|error| format!("apps.toml 解析失败: {error}"))?;
    Ok(layers
        .into_iter()
        .map(|(host, layer)| (host.trim().to_ascii_lowercase(), layer))
        .collect())
}

/// `config.toml` 的文件头注释;保存时放在最前面。
pub const HEADER: &str = "# 掠影配置(TOML)。未知键会被拒绝并记进日志与服务日志。\n\
# 按应用覆盖写在 apps.toml;扩展设置在各 [ext.<id>] 表。\n\n";

/// 配置的 TOML 表形式;保存时与磁盘上的表做键级合并。扩展命名空间原样写回,未知键已在上层拒绝。
pub fn table(cfg: &AppConfig) -> Result<toml::Table, String> {
    let bindings: BTreeMap<&str, &str> = cfg
        .bindings
        .iter()
        .map(|(combo, command)| (combo.as_str(), command.as_str()))
        .collect();
    let triggers: BTreeMap<&str, &str> = cfg
        .triggers
        .iter()
        .map(|(trigger, command)| (trigger.as_str(), command.as_str()))
        .collect();
    let long_term_memory = (!cfg.long_term_memory.is_default()).then_some(cfg.long_term_memory);
    let file = SaveFile {
        page_size: cfg.page_size,
        chinese_punct: cfg.chinese_punct,
        toolbar_scale: cfg.toolbar_scale,
        toolbar_x: cfg.toolbar_pos.map(|pos| pos.0),
        toolbar_y: cfg.toolbar_pos.map(|pos| pos.1),
        shift_toggle: cfg.shift_toggle,
        traditional: cfg.traditional,
        traditional_region: cfg.region.as_str(),
        scheme: cfg.scheme.as_str(),
        aux_code: cfg.aux,
        typing_log: cfg.typing_log,
        predict: cfg.predict,
        ui_layout: cfg.ui_layout.as_str(),
        ui_material: cfg.ui_material.as_str(),
        ui_glass_frost: cfg.ui_glass_frost.clamp(0.0, 1.0),
        ui_font: cfg.ui_font.as_str(),
        ui_candidate_scale: cfg.ui_candidate_scale,
        ui_candidate_width: cfg.ui_candidate_width,
        ui_accent: cfg.ui_accent,
        effects: cfg.effects,
        extensions: &cfg.extensions,
        ocr_engine: cfg.ocr_backend.as_str(),
        update_channel: cfg.update_channel.as_str(),
        long_term_memory,
        bindings,
        triggers,
        ext: &cfg.ext_settings,
    };
    toml::Table::try_from(&file).map_err(|error| format!("配置序列化失败: {error}"))
}

#[derive(Serialize)]
struct SaveFile<'a> {
    page_size: usize,
    chinese_punct: bool,
    toolbar_scale: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    toolbar_x: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    toolbar_y: Option<i32>,
    shift_toggle: bool,
    traditional: bool,
    traditional_region: &'static str,
    scheme: &'static str,
    aux_code: bool,
    typing_log: bool,
    predict: bool,
    ui_layout: &'static str,
    ui_material: &'static str,
    ui_glass_frost: f32,
    ui_font: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    ui_candidate_scale: Option<f32>,
    ui_candidate_width: f32,
    ui_accent: usize,
    effects: bool,
    extensions: &'a [String],
    ocr_engine: &'static str,
    update_channel: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    long_term_memory: Option<LongTermMemoryConfig>,
    bindings: BTreeMap<&'a str, &'a str>,
    triggers: BTreeMap<&'a str, &'a str>,
    ext: &'a BTreeMap<String, BTreeMap<String, Value>>,
}

/// 按应用配置模板。
pub const APPS_TEMPLATE: &str = "\
# 掠影按应用配置:每个应用一节,节名是宿主进程的 exe 名(小写)。
# punct = false     本应用关闭中文标点(直出半角)
# learning = false  本应用不写入学习记录
# 没写的键跟随全局设置。示例(去掉行首 # 生效):
#[notepad.exe]
#punct = false
";
