//! 设置页的数据模型:页面、分组、行与控件描述。
//!
//! 只描述「长什么样、每个控件叫什么」,不碰绘制与几何;Windows 侧把它
//! 转成 Slint 结构渲染,Linux E2E 直接断言这份数据。控件 id 的前缀在
//! [`crate::settings::view::ids`]。

/// 控件标识:同类控件共用前缀,组内按下标区分。
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Id {
    /// 前缀:一组同类控件共用。
    pub base: String,
    /// 组内下标。
    pub index: usize,
}

impl Id {
    pub fn new(base: impl Into<String>, index: usize) -> Self {
        Self {
            base: base.into(),
            index,
        }
    }
}

/// 按钮外观。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ButtonKind {
    Primary,
    Secondary,
    Ghost,
}

/// 一个按钮。
#[derive(Clone, Debug)]
pub struct Button {
    pub id: Id,
    pub text: String,
    pub kind: ButtonKind,
    pub enabled: bool,
}

/// 分段组里的一格。
#[derive(Clone, Debug)]
pub struct SegmentOption {
    pub text: String,
    /// 选中时的文字颜色;None 用默认色。
    pub tint: Option<u32>,
}

/// 候选预览的固定样例词;页面模型与 GPU fetch 共用同一份静态数据。
pub const PREVIEW_WORDS: &[&str] = &[
    "掠影",
    "略影",
    "掠映",
    "月影",
    "略映",
    "掠鹰",
    "略应",
    "掠缨",
    "曾在夜色中捕捉一瞬微光并把这段很长的候选放进列表检查截断效果",
];

/// 候选窗预览的样式与样例候选。设置页改字号、排列或主题色时,
/// 同一份数据直接重画,不经过真实候选窗进程。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CandidatePreview {
    /// 强调色预设下标。
    pub accent: usize,
    /// 候选窗整体倍率。
    pub scale: f32,
    /// 横排在 100% 下的宽度。
    pub width: f32,
    /// true 为竖排,false 为横排。
    pub vertical: bool,
    /// 每页候选数。
    pub page_size: usize,
    /// 样例候选。
    pub candidates: &'static [&'static str],
    /// 候选窗材质。
    pub material: lueying_server::config::UiMaterial,
    /// 玻璃磨砂量。
    pub frost: f32,
    /// 候选窗动效/材质总开关。
    pub effects: bool,
}

impl CandidatePreview {
    /// 从未保存草稿构造预览输入;实时窗口与 compositor fetch 共用。
    pub fn from_config(cfg: &lueying_server::config::AppConfig) -> Self {
        Self {
            accent: cfg.ui_accent,
            scale: cfg.candidate_scale(),
            width: cfg.ui_candidate_width,
            vertical: cfg.ui_layout == lueying_server::config::UiLayout::Vertical,
            page_size: cfg.page_size,
            candidates: PREVIEW_WORDS,
            material: cfg.ui_material,
            frost: cfg.ui_glass_frost,
            effects: cfg.effects,
        }
    }
}

impl SegmentOption {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            tint: None,
        }
    }

    /// 带固定文字颜色的选项(主题色一列用)。
    pub fn tinted(text: impl Into<String>, tint: u32) -> Self {
        Self {
            text: text.into(),
            tint: Some(tint),
        }
    }
}

/// 行右侧的控件。
#[derive(Clone, Debug)]
pub enum Control {
    /// 开关。
    Toggle { id: Id, on: bool },
    /// 分段组;每格按下标有自己的 id,`selected` 是选中格。
    Segment {
        id: Id,
        options: Vec<SegmentOption>,
        selected: usize,
        /// 扩展选项数量和字数可很大;固定每格宽度防止挤出设置页。
        cell_width: Option<f32>,
    },
    /// 一排按钮。
    Buttons { items: Vec<Button> },
    /// 按钮与开关并排:开关贴行右,按钮在它左边。
    ButtonsToggle {
        items: Vec<Button>,
        toggle: Id,
        toggle_on: bool,
    },
    /// 连续滑杆;取值、步进与刻度文字由 spec 给出,拖动时走 set_slider。
    Slider {
        id: Id,
        value: f32,
        spec: SliderSpec,
    },
    /// 候选窗预览;只画不点,占用比普通行更高的区域。
    Preview { id: Id, style: CandidatePreview },
    /// 右侧没有控件。
    None,
}

/// 滑杆的取值范围、步进与刻度文字;0 步进表示连续无级。
#[derive(Clone, Copy, Debug)]
pub struct SliderSpec {
    pub min: f32,
    pub max: f32,
    pub step: f32,
    pub value_text: fn(f32) -> String,
}

/// 一行设置:左边标题与说明,右边一个控件。
#[derive(Clone, Debug)]
pub struct Row {
    pub label: String,
    pub detail: String,
    pub control: Control,
}

/// 分组:小标题 + 若干行。
#[derive(Clone, Debug)]
pub struct Group {
    pub title: String,
    pub rows: Vec<Row>,
}

/// 左栏的一个分类入口。
#[derive(Clone, Debug)]
pub struct NavItem {
    pub id: Id,
    pub text: String,
}

/// 页面:头部、左栏导航、分组与页脚。
#[derive(Clone, Debug)]
pub struct Page {
    pub title: String,
    pub subtitle: String,
    /// 顶部搜索框里的文字。
    pub search: String,
    /// 头部右侧的按钮(检查更新)。
    pub header_button: Option<Button>,
    /// 左栏分类导航。
    pub nav: Vec<NavItem>,
    /// 当前选中的左栏下标。
    pub active_nav: usize,
    pub groups: Vec<Group>,
    /// 页脚提示文字与颜色。
    pub notice: String,
    pub notice_tint: u32,
    /// 页脚右侧的按钮(关闭、保存)。
    pub footer_buttons: Vec<Button>,
}
