//! 设置项的单一来源:配置键、类型、默认值、页面与控件。
//!
//! 设置窗的行与 `lueying-settings --dump-config-schema` 输出的 JSON Schema
//! 都从这里取元数据。新增设置先加一条
//! [`SettingDef`],再决定是否给它一个 [`UiDef`];这样配置解析、界面文案与
//! AI/脚本读取的 schema 不会各写一份。
//!
//! 这里不依赖 Windows:Linux 单测与 E2E 共用同一份表。

use serde_json::{Map, Value, json};

use crate::settings::{model::SliderSpec, view::ids};
use lueying_render::panel::{PANEL_WIDTH_MAX, PANEL_WIDTH_MIN, STRIP_W};
use lueying_server::config::{
    AppConfig, CANDIDATE_SCALE_MAX, CANDIDATE_SCALE_MIN, Channel, OcrBackend, PAGE_SIZE_MAX,
    PAGE_SIZE_MIN, Region, UiLayout, UiMaterial,
};
use lueying_server::shuangpin::SchemeId;

/// 设置窗左栏的页面。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageId {
    #[default]
    Input,
    Candidate,
    Extensions,
    Dictionary,
    About,
}

impl PageId {
    /// 左栏顺序。
    pub const ALL: [PageId; 5] = [
        Self::Input,
        Self::Candidate,
        Self::Extensions,
        Self::Dictionary,
        Self::About,
    ];

    /// 页面标题,同时是左栏文字。
    pub fn title(self) -> &'static str {
        match self {
            Self::Input => "输入",
            Self::Candidate => "候选",
            Self::Extensions => "扩展商店",
            Self::Dictionary => "词库",
            Self::About => "关于",
        }
    }

    /// 左栏控件的稳定 id。
    pub fn nav_id(self) -> &'static str {
        match self {
            Self::Input => "nav-input",
            Self::Candidate => "nav-candidate",
            Self::Extensions => "nav-extensions",
            Self::Dictionary => "nav-dictionary",
            Self::About => "nav-about",
        }
    }

    /// 从左栏控件 id 反查页面。
    pub fn from_nav(base: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|page| page.nav_id() == base)
    }
}

/// 配置默认值;与 `AppConfig::default` 由单测绑定。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DefaultValue {
    Bool(bool),
    Int(i64),
    Number(f32),
    Text(&'static str),
    List,
    Table,
}

/// 配置键的类型与取值范围,用于 JSON Schema。
#[derive(Clone, Copy, Debug)]
pub enum ValueType {
    Bool,
    Int { min: Option<i64>, max: Option<i64> },
    Number { min: Option<f32>, max: Option<f32> },
    Text,
    Enum(&'static [&'static str]),
    List,
    Table,
}

/// 分段控件的一项:配置里存 `value`,界面显示 `label`。
#[derive(Clone, Copy, Debug)]
pub struct Choice {
    pub value: &'static str,
    pub label: &'static str,
}

/// 选项表的紧凑写法:每项 `["配置值", "显示名"]`。
macro_rules! choices {
    ([$([$value:literal, $label:literal]),* $(,)?]) => {
        &[$(Choice { value: $value, label: $label }),*]
    };
}

/// 设置行的控件类型;读写直接落在 [`AppConfig`] 上。
pub enum ControlDef {
    Toggle {
        id: &'static str,
        get: fn(&AppConfig) -> bool,
        set: fn(&mut AppConfig, bool),
    },
    Segment {
        id: &'static str,
        choices: &'static [Choice],
        /// 主题色一列要把预设色画在文字上。
        tinted: bool,
        get: fn(&AppConfig) -> usize,
        set: fn(&mut AppConfig, usize),
    },
    /// 连续滑杆;取值和刻度文字由控件规格提供。
    Slider {
        spec: SliderSpec,
        id: &'static str,
        get: fn(&AppConfig) -> f32,
        set: fn(&mut AppConfig, f32),
    },
}

impl ControlDef {
    pub fn id(&self) -> &'static str {
        match self {
            Self::Toggle { id, .. } | Self::Segment { id, .. } | Self::Slider { id, .. } => id,
        }
    }
}

/// 一个设置在界面上的位置与可见条件。
pub struct UiDef {
    pub page: PageId,
    /// 搜索关键词;为空时用标题与说明。
    pub keywords: &'static str,
    pub control: ControlDef,
    /// 只有返回 true 时才显示这一行。
    pub visible: fn(&AppConfig) -> bool,
}

/// 一条设置:配置键 + 文档文案 + 可选的界面控件。
pub struct SettingDef {
    /// `config.toml` 里的键名。
    pub key: &'static str,
    /// 设置窗里的行标题,也是文档标题。
    pub title: &'static str,
    /// 一行说明,同时用于界面与文档。
    pub detail: &'static str,
    pub value: ValueType,
    pub default: DefaultValue,
    pub ui: Option<UiDef>,
}

/// 查找设置窗控件 id 对应的设置。
pub fn find(id: &str) -> Option<&'static SettingDef> {
    SETTINGS
        .iter()
        .find(|def| def.ui.as_ref().is_some_and(|ui| ui.control.id() == id))
}

/// 按页面列出要在界面上显示的设置。
pub fn on_page(page: PageId) -> impl Iterator<Item = &'static SettingDef> {
    SETTINGS
        .iter()
        .filter(move |def| def.ui.as_ref().is_some_and(|ui| ui.page == page))
}

/// 生成 `config.schema.json`:给脚本与 AI agent 读的配置说明。
pub fn config_schema_json() -> Value {
    let mut properties = Map::new();
    for def in SETTINGS {
        let mut property = Map::new();
        property.insert("title".to_string(), json!(def.title));
        property.insert("description".to_string(), json!(def.detail));
        match def.value {
            ValueType::Bool => {
                property.insert("type".to_string(), json!("boolean"));
            }
            ValueType::Int { min, max } => {
                property.insert("type".to_string(), json!("integer"));
                if let Some(min) = min {
                    property.insert("minimum".to_string(), json!(min));
                }
                if let Some(max) = max {
                    property.insert("maximum".to_string(), json!(max));
                }
            }
            ValueType::Number { min, max } => {
                property.insert("type".to_string(), json!("number"));
                if let Some(min) = min {
                    property.insert("minimum".to_string(), json!(min));
                }
                if let Some(max) = max {
                    property.insert("maximum".to_string(), json!(max));
                }
            }
            ValueType::Text => {
                property.insert("type".to_string(), json!("string"));
            }
            ValueType::Enum(values) => {
                property.insert("type".to_string(), json!("string"));
                property.insert("enum".to_string(), json!(values));
            }
            ValueType::List => {
                property.insert("type".to_string(), json!("array"));
                property.insert("items".to_string(), json!({"type": "string"}));
            }
            ValueType::Table => {
                property.insert("type".to_string(), json!("object"));
                property.insert(
                    "additionalProperties".to_string(),
                    json!({"type": "string"}),
                );
            }
        }
        property.insert("default".to_string(), default_json(def.default));
        if let Some(ui) = &def.ui {
            property.insert("x-lueying-page".to_string(), json!(ui.page.title()));
            if !ui.keywords.is_empty() {
                property.insert("x-lueying-keywords".to_string(), json!(ui.keywords));
            }
        }
        properties.insert(def.key.to_string(), Value::Object(property));
    }
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "掠影 config.toml",
        "description": "掠影输入法用户配置。未知键会报提示。按应用覆盖在 apps.toml。",
        "type": "object",
        "additionalProperties": false,
        "properties": properties,
    })
}

/// 格式化后的 schema 文本;`--dump-config-schema` 直接打印。
pub fn config_schema_text() -> String {
    serde_json::to_string_pretty(&config_schema_json())
        .unwrap_or_else(|error| format!("配置 schema 序列化失败: {error}"))
}

fn default_json(default: DefaultValue) -> Value {
    match default {
        DefaultValue::Bool(value) => json!(value),
        DefaultValue::Int(value) => json!(value),
        DefaultValue::Number(value) => json!(value),
        DefaultValue::Text(value) => json!(value),
        DefaultValue::List => json!([]),
        DefaultValue::Table => json!({}),
    }
}

// ---- 配置读写函数:界面控件与 schema 共用 ----

/// 布尔配置的读写函数;界面只关心字段名。
macro_rules! flag {
    ($get:ident, $set:ident, $field:ident) => {
        fn $get(cfg: &AppConfig) -> bool {
            cfg.$field
        }

        fn $set(cfg: &mut AppConfig, value: bool) {
            cfg.$field = value;
        }
    };
}

flag!(aux_get, aux_set, aux);
flag!(punct_get, punct_set, chinese_punct);
flag!(typing_get, typing_set, typing_log);
flag!(shift_get, shift_set, shift_toggle);
flag!(traditional_get, traditional_set, traditional);

fn scheme_get(cfg: &AppConfig) -> usize {
    SchemeId::ALL
        .iter()
        .position(|id| *id == cfg.scheme)
        .unwrap_or(0)
}

fn scheme_set(cfg: &mut AppConfig, index: usize) {
    if let Some(scheme) = SchemeId::ALL.get(index) {
        cfg.scheme = *scheme;
    }
}

fn region_get(cfg: &AppConfig) -> usize {
    cfg.region as usize
}

fn region_set(cfg: &mut AppConfig, index: usize) {
    cfg.region = Region::from_index(index);
}

/// 工具栏大小的可选倍率;配置里的值只能落在这几档之一(或夹到最近的一档)。
const TOOLBAR_SCALE_VALUES: [f32; 4] = [0.75, 1.0, 1.25, 1.5];
const TOOLBAR_SCALE_CHOICES: &[Choice] = &[
    Choice {
        value: "75",
        label: "75%",
    },
    Choice {
        value: "100",
        label: "100%",
    },
    Choice {
        value: "125",
        label: "125%",
    },
    Choice {
        value: "150",
        label: "150%",
    },
];

fn toolbar_scale_get(cfg: &AppConfig) -> usize {
    TOOLBAR_SCALE_VALUES
        .iter()
        .enumerate()
        .min_by(|a, b| {
            (a.1 - cfg.toolbar_scale)
                .abs()
                .total_cmp(&(b.1 - cfg.toolbar_scale).abs())
        })
        .map(|(index, _)| index)
        .unwrap_or(1)
}

fn toolbar_scale_set(cfg: &mut AppConfig, index: usize) {
    if let Some(scale) = TOOLBAR_SCALE_VALUES.get(index) {
        cfg.toolbar_scale = lueying_render::toolbar::clamp_scale(*scale);
    }
}

fn page_size_get(cfg: &AppConfig) -> f32 {
    cfg.page_size as f32
}

fn page_size_set(cfg: &mut AppConfig, size: f32) {
    cfg.page_size = (size.round() as usize).clamp(PAGE_SIZE_MIN, PAGE_SIZE_MAX);
}

fn candidate_width_get(cfg: &AppConfig) -> f32 {
    cfg.ui_candidate_width
}

fn candidate_width_set(cfg: &mut AppConfig, width: f32) {
    cfg.ui_candidate_width = width.clamp(PANEL_WIDTH_MIN, PANEL_WIDTH_MAX);
}

fn candidate_scale_get(cfg: &AppConfig) -> f32 {
    cfg.candidate_scale()
}

fn candidate_scale_set(cfg: &mut AppConfig, scale: f32) {
    cfg.ui_candidate_scale = Some(scale.clamp(CANDIDATE_SCALE_MIN, CANDIDATE_SCALE_MAX));
}

fn horizontal(cfg: &AppConfig) -> bool {
    cfg.ui_layout == UiLayout::Horizontal
}

fn vertical(cfg: &AppConfig) -> bool {
    cfg.ui_layout == UiLayout::Vertical
}

fn percent(value: f32) -> String {
    format!("{:.0}%", value * 100.0)
}

fn layout_get(cfg: &AppConfig) -> usize {
    usize::from(cfg.ui_layout == UiLayout::Vertical)
}

fn layout_set(cfg: &mut AppConfig, index: usize) {
    cfg.ui_layout = UiLayout::from_index(index);
}

fn material_get(cfg: &AppConfig) -> usize {
    cfg.ui_material.index()
}

fn material_set(cfg: &mut AppConfig, index: usize) {
    cfg.ui_material = UiMaterial::from_index(index);
}

fn frost_get(cfg: &AppConfig) -> f32 {
    cfg.ui_glass_frost.clamp(0.0, 1.0)
}

fn frost_set(cfg: &mut AppConfig, value: f32) {
    cfg.ui_glass_frost = value.clamp(0.0, 1.0);
}

/// 玻璃材质才显示磨砂滑杆。
fn glass_only(cfg: &AppConfig) -> bool {
    cfg.ui_material == UiMaterial::Glass
}

const fn slider(
    id: &'static str,
    get: fn(&AppConfig) -> f32,
    set: fn(&mut AppConfig, f32),
    spec: SliderSpec,
) -> ControlDef {
    ControlDef::Slider { id, get, set, spec }
}

fn accent_get(cfg: &AppConfig) -> usize {
    cfg.ui_accent.min(ACCENT_CHOICES.len().saturating_sub(1))
}

fn accent_set(cfg: &mut AppConfig, index: usize) {
    if index < ACCENT_CHOICES.len() {
        cfg.ui_accent = index;
    }
}

fn ocr_get(cfg: &AppConfig) -> usize {
    usize::from(cfg.ocr_backend == OcrBackend::Ppocr)
}

fn ocr_set(cfg: &mut AppConfig, index: usize) {
    cfg.ocr_backend = OcrBackend::from_index(index);
}

fn channel_get(cfg: &AppConfig) -> usize {
    usize::from(cfg.update_channel == Channel::Beta)
}

fn channel_set(cfg: &mut AppConfig, index: usize) {
    cfg.update_channel = Channel::from_index(index);
}

fn always(_: &AppConfig) -> bool {
    true
}

fn when_traditional(cfg: &AppConfig) -> bool {
    cfg.traditional
}

// ---- 选项表 ----

const SCHEME_CHOICES: &[Choice] = choices!([
    ["full", "全拼"],
    ["xiaohe", "小鹤"],
    ["ziranma", "自然码"],
    ["mspy", "微软"],
    ["sogou", "搜狗"],
]);
const REGION_CHOICES: &[Choice] = choices!([["general", "通用"], ["tw", "台湾"], ["hk", "香港"],]);
const LAYOUT_CHOICES: &[Choice] = choices!([["horizontal", "横排"], ["vertical", "竖排"]]);
const MATERIAL_CHOICES: &[Choice] = choices!([["glass", "液态玻璃"], ["ceramic", "黑瓷"]]);
const ACCENT_CHOICES: &[Choice] = choices!([
    ["0", "蓝"],
    ["1", "青"],
    ["2", "绿"],
    ["3", "紫"],
    ["4", "红"],
    ["5", "橙"],
]);
const OCR_CHOICES: &[Choice] = choices!([["system", "系统"], ["ppocr", "PP-OCRv6"]]);
const CHANNEL_CHOICES: &[Choice] = choices!([["stable", "稳定"], ["beta", "测试"]]);

const fn toggle(
    id: &'static str,
    get: fn(&AppConfig) -> bool,
    set: fn(&mut AppConfig, bool),
) -> ControlDef {
    ControlDef::Toggle { id, get, set }
}

const fn segment(
    id: &'static str,
    choices: &'static [Choice],
    tinted: bool,
    get: fn(&AppConfig) -> usize,
    set: fn(&mut AppConfig, usize),
) -> ControlDef {
    ControlDef::Segment {
        id,
        choices,
        tinted,
        get,
        set,
    }
}

/// 全部配置键。界面能改的带 `ui`,其余只用于 JSON Schema 与文档。
pub static SETTINGS: &[SettingDef] = &[
    SettingDef {
        key: "scheme",
        title: "输入方案",
        detail: "全拼或双拼,共享词库",
        value: ValueType::Enum(&["full", "xiaohe", "ziranma", "mspy", "sogou"]),
        default: DefaultValue::Text("full"),
        ui: Some(UiDef {
            page: PageId::Input,
            keywords: "拼音 全拼 双拼 小鹤 自然码 微软 搜狗",
            control: segment(ids::SCHEME, SCHEME_CHOICES, false, scheme_get, scheme_set),
            visible: always,
        }),
    },
    SettingDef {
        key: "aux_code",
        title: "辅助码",
        detail: "拼音后按 ` 再打 1–2 位五笔码",
        value: ValueType::Bool,
        default: DefaultValue::Bool(false),
        ui: Some(UiDef {
            page: PageId::Input,
            keywords: "五笔 辅码",
            control: toggle(ids::AUX, aux_get, aux_set),
            visible: always,
        }),
    },
    SettingDef {
        key: "chinese_punct",
        title: "中文标点",
        detail: "按中文习惯输出 ，。；：“”",
        value: ValueType::Bool,
        default: DefaultValue::Bool(true),
        ui: Some(UiDef {
            page: PageId::Input,
            keywords: "标点 全角 半角",
            control: toggle(ids::CHINESE_PUNCT, punct_get, punct_set),
            visible: always,
        }),
    },
    SettingDef {
        key: "shift_toggle",
        title: "Shift 单击切中英",
        detail: "按住 Shift 输入大写，单击切换",
        value: ValueType::Bool,
        default: DefaultValue::Bool(true),
        ui: Some(UiDef {
            page: PageId::Input,
            keywords: "中英 切换 大写",
            control: toggle(ids::SHIFT_TOGGLE, shift_get, shift_set),
            visible: always,
        }),
    },
    SettingDef {
        key: "typing_log",
        title: "本地打字记录",
        detail: "按句记下击键与上屏文字,供评测用;只存本机,从不上传,默认关闭",
        value: ValueType::Bool,
        default: DefaultValue::Bool(false),
        ui: Some(UiDef {
            page: PageId::Input,
            keywords: "评测 记录 语料 日志 隐私",
            control: toggle(ids::TYPING_LOG, typing_get, typing_set),
            visible: always,
        }),
    },
    SettingDef {
        key: "traditional",
        title: "输出繁体",
        detail: "候选与上屏使用繁体",
        value: ValueType::Bool,
        default: DefaultValue::Bool(false),
        ui: Some(UiDef {
            page: PageId::Input,
            keywords: "繁体 简体 台湾 香港",
            control: toggle(ids::TRADITIONAL, traditional_get, traditional_set),
            visible: always,
        }),
    },
    SettingDef {
        key: "traditional_region",
        title: "字形地区",
        detail: "台湾、香港按当地常用字形",
        value: ValueType::Enum(&["general", "tw", "hk"]),
        default: DefaultValue::Text("general"),
        ui: Some(UiDef {
            page: PageId::Input,
            keywords: "繁体 字形 台湾 香港",
            control: segment(ids::REGION, REGION_CHOICES, false, region_get, region_set),
            visible: when_traditional,
        }),
    },
    SettingDef {
        key: "page_size",
        title: "每页候选数",
        detail: "拖动调整竖排一页显示的行数",
        value: ValueType::Int {
            min: Some(PAGE_SIZE_MIN as i64),
            max: Some(PAGE_SIZE_MAX as i64),
        },
        default: DefaultValue::Int(5),
        ui: Some(UiDef {
            page: PageId::Candidate,
            keywords: "候选 数量 每页 长度",
            control: slider(
                ids::PAGE_SIZE,
                page_size_get,
                page_size_set,
                SliderSpec {
                    min: PAGE_SIZE_MIN as f32,
                    max: PAGE_SIZE_MAX as f32,
                    step: 1.0,
                    value_text: |value| format!("{value:.0} 条"),
                },
            ),
            visible: vertical,
        }),
    },
    SettingDef {
        key: "ui_candidate_width",
        title: "候选条长度",
        detail: "向右拉长，可以在一页放下更多候选",
        value: ValueType::Number {
            min: Some(PANEL_WIDTH_MIN),
            max: Some(PANEL_WIDTH_MAX),
        },
        default: DefaultValue::Number(STRIP_W),
        ui: Some(UiDef {
            page: PageId::Candidate,
            keywords: "候选 宽度 长度 数量 每页",
            control: slider(
                ids::CANDIDATE_WIDTH,
                candidate_width_get,
                candidate_width_set,
                SliderSpec {
                    min: PANEL_WIDTH_MIN,
                    max: PANEL_WIDTH_MAX,
                    step: 0.0,
                    value_text: |width| percent(width / STRIP_W),
                },
            ),
            visible: horizontal,
        }),
    },
    SettingDef {
        key: "toolbar_scale",
        title: "工具栏大小",
        detail: "工具栏大小,只在 75%–150% 之间调",
        value: ValueType::Enum(&["75", "100", "125", "150"]),
        default: DefaultValue::Text("100"),
        ui: Some(UiDef {
            page: PageId::Input,
            keywords: "工具栏 大小 缩放",
            control: segment(
                ids::TOOLBAR_SCALE,
                TOOLBAR_SCALE_CHOICES,
                false,
                toolbar_scale_get,
                toolbar_scale_set,
            ),
            visible: always,
        }),
    },
    SettingDef {
        key: "ui_layout",
        title: "候选排列",
        detail: "横排挤一行,竖排一行一条",
        value: ValueType::Enum(&["horizontal", "vertical"]),
        default: DefaultValue::Text("horizontal"),
        ui: Some(UiDef {
            page: PageId::Candidate,
            keywords: "候选 横排 竖排 排列",
            control: segment(ids::LAYOUT, LAYOUT_CHOICES, false, layout_get, layout_set),
            visible: always,
        }),
    },
    SettingDef {
        key: "ui_material",
        title: "候选窗材质",
        detail: "液态玻璃可调磨砂,黑瓷用不透明的石墨底色衬出选中项",
        value: ValueType::Enum(&["glass", "ceramic"]),
        default: DefaultValue::Text("glass"),
        ui: Some(UiDef {
            page: PageId::Candidate,
            keywords: "候选 材质 玻璃 陶瓷 质感",
            control: segment(
                ids::MATERIAL,
                MATERIAL_CHOICES,
                false,
                material_get,
                material_set,
            ),
            visible: always,
        }),
    },
    SettingDef {
        key: "ui_glass_frost",
        title: "玻璃质感",
        detail: "从高透到磨砂连续可调",
        value: ValueType::Number {
            min: Some(0.0),
            max: Some(1.0),
        },
        default: DefaultValue::Number(0.0),
        ui: Some(UiDef {
            page: PageId::Candidate,
            keywords: "玻璃 通透 磨砂 高透 模糊 质感 滑杆",
            control: slider(
                ids::FROST,
                frost_get,
                frost_set,
                SliderSpec {
                    min: 0.0,
                    max: 1.0,
                    step: 0.05,
                    value_text: percent,
                },
            ),
            visible: glass_only,
        }),
    },
    SettingDef {
        key: "ui_font",
        title: "候选字号",
        detail: "旧版字号档位",
        value: ValueType::Enum(&["small", "standard", "large"]),
        default: DefaultValue::Text("standard"),
        ui: None,
    },
    SettingDef {
        key: "ui_candidate_scale",
        title: "整体大小",
        detail: "等比调整文字、间距和候选窗",
        value: ValueType::Number {
            min: Some(CANDIDATE_SCALE_MIN),
            max: Some(CANDIDATE_SCALE_MAX),
        },
        default: DefaultValue::Number(1.0),
        ui: Some(UiDef {
            page: PageId::Candidate,
            keywords: "候选 字体 字号 大小 缩放",
            control: slider(
                ids::CANDIDATE_SCALE,
                candidate_scale_get,
                candidate_scale_set,
                SliderSpec {
                    min: CANDIDATE_SCALE_MIN,
                    max: CANDIDATE_SCALE_MAX,
                    step: 0.0,
                    value_text: percent,
                },
            ),
            visible: always,
        }),
    },
    SettingDef {
        key: "ui_accent",
        title: "主题色",
        detail: "候选窗的强调色,高对比度下跟随系统",
        value: ValueType::Enum(&["0", "1", "2", "3", "4", "5"]),
        default: DefaultValue::Int(0),
        ui: Some(UiDef {
            page: PageId::Candidate,
            keywords: "主题 颜色 强调色 外观",
            control: segment(ids::ACCENT, ACCENT_CHOICES, true, accent_get, accent_set),
            visible: always,
        }),
    },
    SettingDef {
        key: "effects",
        title: "弹性动效",
        detail: "候选窗出现、翻页与高亮的弹簧阻尼动效",
        value: ValueType::Bool,
        default: DefaultValue::Bool(true),
        ui: None,
    },
    SettingDef {
        key: "predict",
        title: "下一词联想",
        detail: "按本机上屏词序补全",
        value: ValueType::Bool,
        default: DefaultValue::Bool(true),
        ui: None,
    },
    SettingDef {
        key: "ocr_engine",
        title: "截图识别",
        detail: "系统 OCR 零依赖;PP-OCRv6 首次识别时加载",
        value: ValueType::Enum(&["system", "ppocr"]),
        default: DefaultValue::Text("system"),
        ui: Some(UiDef {
            page: PageId::Extensions,
            keywords: "OCR 截图 识别 模型",
            control: segment(ids::OCR, OCR_CHOICES, false, ocr_get, ocr_set),
            visible: always,
        }),
    },
    SettingDef {
        key: "update_channel",
        title: "更新渠道",
        detail: "稳定只认正式版;测试跟进预发布 Release",
        value: ValueType::Enum(&["stable", "beta"]),
        default: DefaultValue::Text("stable"),
        ui: Some(UiDef {
            page: PageId::About,
            keywords: "更新 升级 测试版 稳定版",
            control: segment(
                ids::CHANNEL,
                CHANNEL_CHOICES,
                false,
                channel_get,
                channel_set,
            ),
            visible: always,
        }),
    },
    SettingDef {
        key: "extensions",
        title: "运行期扩展",
        detail: "启用的扩展 id 列表;在「扩展」页选择与排序",
        value: ValueType::List,
        default: DefaultValue::List,
        ui: None,
    },
    SettingDef {
        key: "bindings",
        title: "扩展热键",
        detail: "组合键 → 命令 id;用 `lueying ext` 或手工编辑维护",
        value: ValueType::Table,
        default: DefaultValue::Table,
        ui: None,
    },
    SettingDef {
        key: "triggers",
        title: "动作触发词",
        detail: "触发词 → 命令 id;整串匹配后出现动作候选",
        value: ValueType::Table,
        default: DefaultValue::Table,
        ui: None,
    },
    SettingDef {
        key: "ext",
        title: "扩展设置",
        detail: "[ext.<id>] 命名空间;由扩展清单声明的 schema 校验",
        value: ValueType::Table,
        default: DefaultValue::Table,
        ui: None,
    },
];

#[cfg(test)]
mod tests;
