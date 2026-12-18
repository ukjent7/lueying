//! 面板布局:窗口尺寸、行矩形与命中测试;绘制与命中共用同一份几何。
//!
//! 只认数据:令牌、尺寸与内容都由调用方给定(server 传参),本文件
//! 不持主题常量。文字宽度由 [`Measure`] 给出:Windows 侧用 DirectWrite
//! 实量,无字体的 E2E 与兜底路径用 [`Estimate`] 估算。布局与绘制必须
//! 用同一个实现,保证所指即所画。
//!
//! 候选窗有两个形态:组句中的**固定条**(宽度恒定、单行等宽槽、超宽
//! 截断,对齐 macOS 候选条)与**展开棋盘**(Tab 或条尾 ⌄ 切换,每行四个
//! 序号、同高;同行可再分配空余宽度,收起按钮浮在首行右端)。只有展开才形变。
//!
//! 圆角按 Apple 的三类形状:固定、胶囊、同心。候选窗是胶囊(半径 =
//! 半高);槽内胶囊半径 = 窗半径 − 上下留白,左右留白与上下相等,
//! 两级圆角共用同一个圆心。菜单、徽标、工具栏是固定半径的控件。

use unicode_segmentation::UnicodeSegmentation;

use crate::paint::{Canvas, Color, Point};

mod grid;
pub use grid::{GridAnchor, GridLayout, GridStep};

/// 列表上下内边距;上下对称,行区在窗口里竖直居中。
const PAD_Y: f32 = 5.0;
/// 候选间距(`gap_1`)。
pub const GAP: f32 = 4.0;
/// 列表左右内边距;与上下留白相等,内层胶囊才能和窗口圆角同心。
pub const PAD_X: f32 = PAD_Y;
/// 展开网格与竖排面板的圆角(逻辑像素);胶囊形态按短边半高计算。
const STACK_RADIUS: f32 = 20.0;
/// 槽内左右留白;选中槽是胶囊,两端有弧,文字与序号都要收进来。
pub const ITEM_PAD: f32 = 10.0;
/// 序号字宽。
const INDEX_W: f32 = 12.0;
/// 序号与候选文字的间距。
const INDEX_GAP: f32 = 4.0;
/// 候选文字距槽左缘的距离;布局、绘制与命中共用。
pub const TEXT_X: f32 = ITEM_PAD + INDEX_W + INDEX_GAP;
/// 竖排列沿用同一圈留白,整宽槽的圆角才能和窗口同心。
const COL_PAD_X: f32 = PAD_X;

/// 固定条的窗口宽度(逻辑像素);打字期间恒定,内容超宽截断。
pub const STRIP_W: f32 = 480.0;
/// 候选条可拉长到的宽度范围(逻辑像素,100% 倍率下)。
pub const PANEL_WIDTH_MIN: f32 = 360.0;
pub const PANEL_WIDTH_MAX: f32 = 680.0;
/// 条尾展开按钮(⌄)的方格边长。
const CHEVRON: f32 = 22.0;
/// 条尾与控制轨共用的水平内缩:展开/收起期间圆心对齐,按钮不重新定位。
const CHEVRON_INSET: f32 = 9.0;
/// 棋盘每行的基准格数,长候选可以跨格。
pub const GRID_COLS: usize = 4;
/// 棋盘文字两侧的最小留白;同一份内距用于排布、绘制与命中。
pub const GRID_TEXT_PAD: f32 = 8.0;
/// 展开棋盘的行数;滚动按整行推进,候选列始终对齐。
pub const GRID_ROWS: usize = 6;
/// 短候选每条占一格时的一屏上限。
pub const GRID_MAX: usize = GRID_COLS * GRID_ROWS;
/// 滚动条静止/悬停宽度:细条不挡候选,悬停时展开到方便抓取。
pub const SCROLLBAR_IDLE: f32 = 3.0;
pub const SCROLLBAR_HOVER: f32 = 7.0;
/// 右侧控制轨与棋盘之间的间距;收起钮和滚动条共用这一条竖线。
const RAIL_GAP: f32 = 2.0;
/// 滚动条轨道距面板底缘的留白。
const RAIL_BOTTOM: f32 = 10.0;

/// 候选排列:横排挤一行自动换行,竖排一行一条。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Wrap,
    Column,
}

/// 展开网格的一条候选;`index` 是全量候选里的绝对序号,点选走 `PickIndex`。
#[derive(Clone, Debug)]
pub struct GridItem {
    pub text: String,
    pub index: usize,
    /// 当前高亮;棋盘里垫整格黄釉胶囊。
    pub selected: bool,
}

/// 展开棋盘滚动条的行数、每屏行数和当前首行(从 0 开始)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scroll {
    pub offset: usize,
    pub len: usize,
    pub cap: usize,
}

/// 一帧面板的全部输入。
#[derive(Clone, Debug)]
pub struct PanelSpec {
    /// 已缩放的条宽/估宽下限;横排为 0 时用默认条宽,竖排作为估宽下限。
    pub width: f32,
    /// 候选文字的最大宽度(截断用)。
    pub max_text_width: f32,
    /// true = 展开网格;false = 固定条。竖排一律按自然尺寸,忽略此位。
    pub expand: bool,
    /// 当前页候选。
    pub items: Vec<Item>,
    /// 展开棋盘的候选:当前可见的一屏,点选带绝对序号。
    /// 每屏从首行开始,长候选可跨格。
    pub grid: Vec<GridItem>,
    /// 展开棋盘的滚动位置;固定条为 `None`。
    pub scroll: Option<Scroll>,
    pub layout: Layout,
}

impl PanelSpec {
    /// 固定条形态只属于横排;竖排与展开互斥。
    pub fn is_strip(&self) -> bool {
        !self.expand && matches!(self.layout, Layout::Wrap)
    }
}

/// 面板外观令牌;字段与 server 的 `theme::Colors` 一一对应,值为 0xRRGGBB。
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub bg: u32,
    /// 设置窗这类「整块窗口」的底色;候选窗本身不用它。
    pub window_bg: u32,
    pub surface_alt: u32,
    pub border: u32,
    /// 输入框、次级按钮的描边。
    pub border_strong: u32,
    pub text: u32,
    pub text_secondary: u32,
    pub text_tertiary: u32,
    pub accent: u32,
    /// 主色填充上的文字色。
    pub on_accent: u32,
    /// 分段控件选中格;浅色下浮起,深色下比轨道亮一档。
    pub segment: u32,
    /// 开关关闭时的轨道。
    pub off_bg: u32,
    /// 开关关闭时的旋钮。
    pub knob_off: u32,
    /// 危险操作(清空)的文字色与底色。
    pub danger: u32,
    pub danger_soft: u32,
    pub accent_text: u32,
    pub selected_bg: u32,
    pub selected_text: u32,
    /// 非选中候选的悬停底色。
    pub hover: u32,
}

impl Palette {
    /// 浅色令牌;Linux 与 macOS 候选窗直接使用。
    pub const LIGHT: Palette = Palette {
        bg: 0xffffff,
        window_bg: 0xf3f4f7,
        surface_alt: 0xf7f8fa,
        border: 0xe2e4e9,
        border_strong: 0xcfd2d9,
        text: 0x1b1c1f,
        text_secondary: 0x5f636b,
        text_tertiary: 0x6a6e77,
        accent: 0x2f6fed,
        on_accent: 0xffffff,
        segment: 0xffffff,
        off_bg: 0xd9dce3,
        knob_off: 0xffffff,
        danger: 0xb3261e,
        danger_soft: 0xfdecea,
        accent_text: 0x2459c9,
        selected_bg: 0xeaf1ff,
        selected_text: 0x1b1c1f,
        hover: 0xf0f2f6,
    };

    /// 深色令牌,与 `LIGHT` 配套。
    pub const DARK: Palette = Palette {
        bg: 0x202127,
        window_bg: 0x17181c,
        surface_alt: 0x262830,
        border: 0x30323a,
        border_strong: 0x42454f,
        text: 0xecedf2,
        text_secondary: 0xa6aab4,
        text_tertiary: 0x8e929c,
        accent: 0x2f6fed,
        on_accent: 0xffffff,
        segment: 0x343741,
        off_bg: 0x3a3d46,
        knob_off: 0xffffff,
        danger: 0xf28b82,
        danger_soft: 0x3a2424,
        accent_text: 0x7aa7ff,
        selected_bg: 0x2a3b57,
        selected_text: 0xecedf2,
        hover: 0x2a2c34,
    };
}

/// 候选行字号与行高;随「候选字号」档位缩放,拼音行保持小字。
#[derive(Clone, Copy, Debug)]
pub struct Metrics {
    /// 候选文字字号。
    pub text: f32,
    /// 序号/注音字号。
    pub small: f32,
    /// 候选行高(含行距);窗口高度与菜单锚点用。
    pub row: f32,
}

impl Metrics {
    pub fn standard() -> Self {
        Self::scaled(1.0)
    }

    pub fn scaled(factor: f32) -> Self {
        Self {
            text: 17.0 * factor,
            small: 11.0 * factor,
            row: 34.0 * factor,
        }
    }

    /// 渲染行高，扣掉同倍率缩放的行间距。
    pub fn visual_row(&self) -> f32 {
        self.row - GAP * self.scale()
    }

    /// 绘制常量的缩放系数(候选字号档 × 显示器 DPI);菜单锚点等
    /// 窗口层换算也用它,保证命中与绘制一致。
    pub fn scale(&self) -> f32 {
        scale_of(self)
    }

    /// 文字宽度折算成字号倍数:ASCII 约半个字宽,其余按全角算。
    pub fn text_units(text: &str) -> f32 {
        text.chars()
            .map(|c| if c.is_ascii() { 0.53 } else { 1.0 })
            .sum()
    }
}

/// 全部绘制常量随 `metrics` 线性缩放(候选字号档 × 显示器 DPI);
/// 标准档 100% 缩放下 s=1。
fn scale_of(metrics: &Metrics) -> f32 {
    metrics.row / 34.0
}

/// 布局矩形(逻辑像素);布局、命中与窗口层换算的通用单位。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Rect {
    pub fn from_xywh(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        }
    }

    pub fn from_ltrb(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn width(&self) -> f32 {
        self.right - self.left
    }

    pub fn height(&self) -> f32 {
        self.bottom - self.top
    }

    pub fn center_x(&self) -> f32 {
        (self.left + self.right) / 2.0
    }

    pub fn center_y(&self) -> f32 {
        (self.top + self.bottom) / 2.0
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

/// 同心圆角:内层半径 = 外层半径 − 间距;间距过大时退回 `minimum`。
/// Apple 的 `ConcentricRectangle` 用同一定义,胶囊是半径等于半高的特例。
pub fn concentric_radius(outer: f32, gap: f32, minimum: f32) -> f32 {
    (outer - gap).max(minimum)
}

/// 短边的一半是胶囊半径;横条和过窄的矩形都不会超出边界。
pub fn capsule_radius(width: f32, height: f32) -> f32 {
    width.min(height).max(0.0) * 0.5
}

/// 横排固定条用胶囊,展开与竖排使用独立面板圆角。
pub fn surface_radius(is_strip: bool, width: f32, height: f32, scale: f32) -> f32 {
    let limit = capsule_radius(width, height);
    if is_strip {
        limit
    } else {
        (STACK_RADIUS * scale).min(limit)
    }
}

/// 选中槽釉面的上下两端:玻璃把亮面黄的明度拉开,底缘往琥珀收,
/// 实底主题只轻抬一档,系统蓝保留原生身份。
pub fn selection_stops(rgb: u32, glass: bool) -> (u32, u32) {
    let scale = |factor: f32| {
        let channel =
            |shift: u32| (((rgb >> shift) & 0xff) as f32 * factor).clamp(0.0, 255.0) as u32;
        (channel(16) << 16) | (channel(8) << 8) | channel(0)
    };
    if glass {
        // 黄釉底缘偏琥珀:绿色压得比红色多,蓝色收到最低,免得发橄榄。
        let channel = |shift: u32, factor: f32| {
            (((rgb >> shift) & 0xff) as f32 * factor).clamp(0.0, 255.0) as u32
        };
        let bottom = (channel(16, 0.88) << 16) | (channel(8, 0.79) << 8) | channel(0, 0.60);
        (scale(1.12), bottom)
    } else {
        (scale(1.06), scale(0.94))
    }
}

/// 胶囊在 `y` 处的水平内缩;贴边的高光与釉根线收进圆角里,不会越出轮廓。
pub fn capsule_inset(rect: Rect, y: f32) -> f32 {
    let radius = rect.height() * 0.5;
    let dy = (y - rect.center_y()).abs();
    radius - (radius * radius - dy * dy).max(0.0).sqrt()
}

/// 文字测宽;同一份布局必须自始至终用同一个实现,否则量出来的窗
/// 装不下画出来的字。
pub trait Measure {
    fn width(&self, text: &str, size: f32) -> f32;
}

/// 字号倍率估算:ASCII 约半宽,其余按全角。没有 DirectWrite 时的
/// 兜底(E2E 像素测试、光栅自检的估算路径)。
pub struct Estimate;

impl Measure for Estimate {
    fn width(&self, text: &str, size: f32) -> f32 {
        size * Metrics::text_units(text)
    }
}

/// 单条候选;`hint` 为注音/来源小字,空串不画。
#[derive(Clone, Debug)]
pub struct Item {
    pub text: String,
    pub hint: String,
    pub selected: bool,
}

/// 候选列表的动效:翻页滑入的横向位移与透明度;其余层不动。
#[derive(Clone, Copy, Debug)]
pub struct ListFx {
    pub dx: f32,
    pub opacity: f32,
}

impl ListFx {
    pub const NEUTRAL: ListFx = ListFx {
        dx: 0.0,
        opacity: 1.0,
    };
}

/// 鼠标命中区域;窗口层把命中翻译成点选/展开请求。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    /// 背景或空白处。
    Nothing,
    /// 当前页第 index 条候选。
    Item(usize),
    /// 展开网格第 index(绝对序号)条候选。
    GridItem(usize),
    /// 条尾的展开/收起按钮。
    Expand,
}

/// 右键菜单项;动作与文案由宿主按同一套语义消费。
pub const MENU_ITEMS: [&str; 2] = ["置顶", "降权"];

/// 单条候选的估算宽度:左右留白、序号、文字与注音。
pub fn item_width(item: &Item, metrics: &Metrics, measure: &dyn Measure) -> f32 {
    item_row_width(&item.text, &item.hint, metrics, measure)
}

/// 注音/来源小字的宽度,已含与正文之间那 4px;空注音为 0。
/// 估宽、截断预算与绘制共用这一份,三处不会各算一个宽度。
fn hint_budget(hint: &str, metrics: &Metrics, measure: &dyn Measure) -> f32 {
    if hint.is_empty() {
        return 0.0;
    }
    let s = metrics.scale();
    4.0 * s + measure.width(hint, metrics.small).min(100.0 * s)
}

/// `item_width` 的文本形参版:不必为估宽克隆整条候选。
pub fn item_row_width(text: &str, hint: &str, metrics: &Metrics, measure: &dyn Measure) -> f32 {
    let s = metrics.scale();
    let hint_width = hint_budget(hint, metrics, measure);
    // 正文与注音之间再让一段间距,注音为空时不留。
    let hint_gap = if hint_width > 0.0 { 4.0 * s } else { 0.0 };
    // 左留白(10)+序号(12)+间距(4)+候选文字+注音+右留白(10)。
    TEXT_X * s + measure.width(text, metrics.text) + hint_gap + hint_width + ITEM_PAD * s
}

/// 候选正文在当前行矩形里的可用宽度;固定条、竖排与展开前的行共用
/// 同一份预算,绘制、命中与窗口控件不会按两套边界截断。
pub fn item_text_budget(
    spec: &PanelSpec,
    item: &Item,
    rect: Rect,
    metrics: &Metrics,
    measure: &dyn Measure,
) -> f32 {
    let s = metrics.scale();
    // 固定条不画注音,注音也就不占正文的预算。
    let hint = if spec.is_strip() {
        0.0
    } else {
        hint_budget(&item.hint, metrics, measure)
    };
    let chrome = (TEXT_X + ITEM_PAD) * s;
    let room = (rect.width() - chrome - hint).max(0.0);
    if spec.is_strip() {
        // 排槽时用的是屏幕坐标的右缘。沿用同一比较,避免减回局部宽度
        // 时的浮点舍入把刚好装下的短词误判为需要省略。
        let text = measure.width(&item.text, metrics.text);
        if text <= strip_text_max(metrics) && rect.left + (chrome + text) <= rect.right {
            return text;
        }
    }
    if !spec.is_strip() && spec.max_text_width > 0.0 {
        room.min(spec.max_text_width)
    } else {
        room
    }
}

/// CJK 墨迹相对 Rune 行盒的几何,以 Noto Sans SC 17px 实机帧标定,随字号线性。
/// 行盒钉在容器顶时,墨迹顶距盒顶 3px、墨迹高 0.88em。
/// 候选窗、工具栏、选择面板与设置页预览共用这一份,避免预览与真实控件差 1–2px。
pub const INK_TOP: f32 = 3.0 / 17.0;
pub const INK_HEIGHT: f32 = 15.0 / 17.0;

/// 文本在 `h` 高容器里视觉居中的 y:补偿 CJK 墨迹在行盒里的偏上。
/// 用 `h * 0.5 - (INK_TOP + INK_HEIGHT * 0.5) * size` 而不是行盒居中;
/// Rune 的 `center_y`/`align_y` 居中行盒,而候选字要的是墨迹居中。
pub fn ink_y(h: f32, size: f32) -> f32 {
    h * 0.5 - (INK_TOP + INK_HEIGHT * 0.5) * size
}

/// 超宽截断:按 grapheme cluster 保留头尾,中间补省略号。
/// 不能按 `char` 切:emoji ZWJ、组合附加符号会被切成半个字。
/// 布局与绘制共用同一份输出。
///
/// 取舍规则:头尾各留一个簇起步,哪边少就往哪边添。因为宽度随内容
/// 单调(多一个簇不会变窄),能走到平衡态 `(k, k)` 当且仅当 `(k, k)`
/// 与 `(k, k-1)` 都放得下,两者都随 `k` 单调,所以平衡点可以直接二分;
/// 一旦某一侧先放不下,另一侧再增加已证明会失败,剩下的只是那个方向
/// 上的最远边界。整个函数只需 `O(log g)` 次测宽,旧实现逐个簇试,
/// 每次还要把整串重新排版,是 `O(g²)`。
pub fn ellipsize(text: &str, max_width: f32, size: f32, measure: &dyn Measure) -> String {
    if measure.width(text, size) <= max_width {
        return text.to_string();
    }
    const MARKER: &str = "…";
    if measure.width(MARKER, size) > max_width {
        return String::new();
    }
    let ends: Vec<usize> = text
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .chain([text.len()])
        .collect();
    let count = ends.len() - 1;
    // 省略号至少要替掉一个簇,所以头尾合计最多 count - 1 个。
    let cap = count.saturating_sub(1);
    // 试宽共用一块缓冲:每个候选都只是「头 + … + 尾」的切片拼接。
    let mut trial = String::with_capacity(text.len() + MARKER.len());
    let mut fits = |head: usize, tail: usize| {
        trial.clear();
        trial.push_str(&text[..ends[head]]);
        trial.push_str(MARKER);
        trial.push_str(&text[ends[count - tail]..]);
        measure.width(&trial, size) <= max_width
    };
    // `(0, 0)` 表示只留省略号;其余都是最终保留的头尾簇数。
    let mut shown = (0, 0);
    if count > 2 && fits(1, 1) {
        // 最大的可达平衡态:能走到 `(k, k)`,`2k` 也不能超过上限。
        let balanced = farthest(1, cap / 2, |k| fits(k, k) && (k == 1 || fits(k, k - 1)));
        shown = (balanced, balanced);
        if 2 * balanced < cap {
            // 平衡后先试补头,不成再试补尾;补上后另一侧每步都放不下,
            // 于是只剩那一个坐标在长,对它的最远边界二分。
            let limit = cap - balanced;
            if fits(balanced + 1, balanced) {
                let head = farthest(balanced + 1, limit, |head| fits(head, balanced));
                shown = (head, balanced);
            } else if fits(balanced, balanced + 1) {
                let tail = farthest(balanced + 1, limit, |tail| fits(balanced, tail));
                shown = (balanced, tail);
            }
        }
    } else if count > 1 {
        // 头尾各一个放不下(或只有两个簇):先保头,再保尾,否则只留省略号。
        if fits(1, 0) {
            shown = (1, 0);
        } else if fits(0, 1) {
            shown = (0, 1);
        }
    }
    let (head, tail) = shown;
    let mut out = String::with_capacity(text.len() + MARKER.len());
    out.push_str(&text[..ends[head]]);
    out.push_str(MARKER);
    out.push_str(&text[ends[count - tail]..]);
    out
}

/// 单调谓词下最大的可行值:已知 `start` 可行,在 `[start, limit]` 里二分。
/// 可行/不可行只翻转一次,二分才是对的;`ellipsize` 的两处搜索
/// (最大的平衡态、偏向一侧后那一侧的最远边界)都是这种形状。
fn farthest(start: usize, limit: usize, mut feasible: impl FnMut(usize) -> bool) -> usize {
    let (mut low, mut high) = (start + 1, limit);
    let mut far = start;
    while low <= high {
        let middle = (low + high) / 2;
        if feasible(middle) {
            far = middle;
            low = middle + 1;
        } else {
            high = middle - 1;
        }
    }
    far
}

/// 当前页在候选列表里的下标区间;页号越界时收进最后一页。
///
/// 固定条与展开棋盘都只画这一区间;引擎的页号、高亮与点选按同一份
/// 页大小换算,翻页后候选与数字键才不会错位。
pub fn page_bounds(page: usize, page_size: usize, len: usize) -> std::ops::Range<usize> {
    let ps = page_size.max(1);
    let pages = len.div_ceil(ps).max(1);
    let start = page.min(pages - 1) * ps;
    // 最后一页的 `start + ps` 可能越过 usize 上限(例如 len = usize::MAX、
    // page_size = usize::MAX - 1):饱和加法先夹住,再按长度收尾。
    start..start.saturating_add(ps).min(len)
}

/// 展开棋盘的滚动条:轨道与滑块;候选不足一屏时返回 None。
/// `hover` 为 true 时展开到 7px,方便鼠标抓取。
pub fn scrollbar_rects(
    scroll: Scroll,
    width: f32,
    height: f32,
    metrics: &Metrics,
    hover: bool,
) -> Option<(Rect, Rect)> {
    if scroll.cap == 0 || scroll.len <= scroll.cap {
        return None;
    }
    let s = scale_of(metrics);
    let bar_w = if hover {
        SCROLLBAR_HOVER
    } else {
        SCROLLBAR_IDLE
    } * s;
    let top = rail_top(metrics);
    // 底部再留一截,不贴面板底缘——滚动条在 rail 里有上下层级。
    let bottom = height - PAD_Y * s - RAIL_BOTTOM * s;
    let track = Rect::from_xywh(
        rail_center(width, s) - bar_w * 0.5,
        top,
        bar_w,
        (bottom - top).max(0.0),
    );
    let max_scroll = scroll.len - scroll.cap;
    let frac = scroll.offset.min(max_scroll) as f32 / max_scroll as f32;
    let thumb_h = (scroll.cap as f32 / scroll.len as f32 * track.height())
        .max(18.0 * s)
        .min(track.height());
    let thumb_y = track.top + (track.height() - thumb_h) * frac;
    Some((
        track,
        Rect::from_xywh(track.left, thumb_y, track.width(), thumb_h),
    ))
}

/// 滚动条的命中结果:按在滑块上还是轨道空白处。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollHit {
    Thumb,
    Track,
}

/// 滚动条命中:视觉细条外侧有 16px 宽的隐形命中区。
pub fn scrollbar_hit(
    scroll: Scroll,
    width: f32,
    height: f32,
    metrics: &Metrics,
    x: f32,
    y: f32,
) -> Option<ScrollHit> {
    let (track, thumb) = scrollbar_rects(scroll, width, height, metrics, true)?;
    let s = scale_of(metrics);
    // 整条控制轨都可抓;它已在棋盘右侧,不会压住候选格。
    let hit = Rect::from_xywh(rail_left(width, s), track.top, CHEVRON * s, track.height());
    if !hit.contains(x, y) {
        return None;
    }
    Some(if thumb.contains(x, y) {
        ScrollHit::Thumb
    } else {
        ScrollHit::Track
    })
}

/// 滚动条上的鼠标纵坐标 → 滚动起点;`grab` 是拖动时鼠标相对滑块顶部的偏移。
pub fn scrollbar_offset(
    scroll: Scroll,
    width: f32,
    height: f32,
    metrics: &Metrics,
    y: f32,
    grab: Option<f32>,
) -> usize {
    let Some((track, thumb)) = scrollbar_rects(scroll, width, height, metrics, true) else {
        return scroll.offset;
    };
    let travel = (track.height() - thumb.height()).max(1.0);
    let top = match grab {
        Some(grab) => (y - grab).clamp(track.top, track.bottom - thumb.height()),
        None => y - thumb.height() * 0.5,
    };
    let frac = ((top - track.top) / travel).clamp(0.0, 1.0);
    let max_scroll = scroll.len - scroll.cap;
    (frac * max_scroll as f32).round() as usize
}

/// 固定条单条正文的显示上限:约 10 个全角字。长句不再整条占满,
/// 让同一页至少能放下两条;完整文本仍在展开棋盘里可选。
const STRIP_TEXT_CHARS: f32 = 10.0;

fn strip_text_max(metrics: &Metrics) -> f32 {
    STRIP_TEXT_CHARS * metrics.text
}

/// 固定条能放下几条候选:按截断后的显示宽度从左往右排,放不下为止。
/// 数字键最多选到 9,条数也就到 9;单字输入时窄候选多,自然能排上七八条。
pub fn strip_capacity(widths: impl Iterator<Item = f32>, metrics: &Metrics) -> usize {
    strip_capacity_for_width(widths, metrics, STRIP_W * metrics.scale())
}

/// 按给定条宽算本页能放下几条;窗口宽度可被设置页拉长，
/// 容量与槽矩形必须跟着换。
pub fn strip_capacity_for_width(
    widths: impl Iterator<Item = f32>,
    metrics: &Metrics,
    width: f32,
) -> usize {
    let s = scale_of(metrics);
    let usable = width - PAD_X * s - chevron_zone(s);
    // 单条候选的固定开销:左右留白、序号与间距。
    let chrome = (TEXT_X + ITEM_PAD) * s;
    let text_max = strip_text_max(metrics);
    let mut count = 0usize;
    let mut used = 0.0f32;
    for text_w in widths {
        let item_w = text_w.min(text_max) + chrome;
        if count > 0 && used + GAP * s + item_w > usable {
            break;
        }
        used += if count > 0 { GAP * s } else { 0.0 } + item_w;
        count += 1;
        if count >= 9 {
            break;
        }
    }
    count.max(1)
}

/// 一行候选的顶边:列表从 `PAD_Y` 起,每行推进一个 `metrics.row`。
/// 固定条、竖排与棋盘共用这一份行距公式。
fn row_top(row: usize, metrics: &Metrics) -> f32 {
    PAD_Y * metrics.scale() + row as f32 * metrics.row
}

/// 固定条的槽矩形。条宽固定时按比例分配剩余的文字空间，
/// 页大小已定的后续页不会因为长候选少画一条。
fn strip_rects(
    spec: &PanelSpec,
    metrics: &Metrics,
    measure: &dyn Measure,
    width: f32,
) -> Vec<Rect> {
    let s = scale_of(metrics);
    let right = width - chevron_zone(s);
    let mut x = PAD_X * s;
    let mut rects = Vec::with_capacity(spec.items.len());
    let chrome = (TEXT_X + ITEM_PAD) * s;
    let item_max = strip_text_max(metrics) + chrome;
    let widths: Vec<_> = spec
        .items
        .iter()
        .map(|item| (chrome + measure.width(&item.text, metrics.text)).min(item_max))
        .collect();
    let gaps = GAP * s * widths.len().saturating_sub(1) as f32;
    let available = (right - x - gaps).max(0.0);
    let natural = widths.iter().sum::<f32>();
    let fixed = chrome * widths.len() as f32;
    let ratio = if spec.width > 0.0 && natural > available && natural > fixed {
        ((available - fixed) / (natural - fixed)).clamp(0.0, 1.0)
    } else {
        1.0
    };
    for natural in widths {
        let item_w = if ratio < 1.0 {
            chrome + (natural - chrome) * ratio
        } else {
            natural
        };
        if spec.width <= 0.0 && !rects.is_empty() && x + item_w > right {
            break;
        }
        rects.push(Rect::from_xywh(
            x,
            row_top(0, metrics),
            item_w.min((right - x).max(0.0)),
            metrics.visual_row(),
        ));
        x += item_w + GAP * s;
    }
    rects
}

/// 右侧控制轨的左侧 x:棋盘到此为止,收起钮与滚动条都落在轨内。
fn rail_left(width: f32, s: f32) -> f32 {
    // 与收起态按钮共用 CHEVRON_INSET:rail 圆心与条上箭头圆心重合,
    // 形变前后不跳位。
    width - (CHEVRON_INSET + CHEVRON) * s
}

/// 控制轨中心 x;收起钮圆心与滚动条中线共用。
fn rail_center(width: f32, s: f32) -> f32 {
    rail_left(width, s) + CHEVRON * 0.5 * s
}

/// 条尾(⌄ 按钮 + 右留白)占掉的宽度;候选可容纳区到此为止,
/// 容量估算与槽矩形共用这一份。
fn chevron_zone(s: f32) -> f32 {
    (CHEVRON_INSET + CHEVRON + 6.0) * s
}

/// 条尾按钮的顶边:行内竖直居中。收起钮与滚动条轨道都从这里算。
fn chevron_top(metrics: &Metrics) -> f32 {
    let s = metrics.scale();
    PAD_Y * s + (metrics.visual_row() - CHEVRON * s) * 0.5
}

/// 滚动条轨道顶部:从收起钮下缘再留 2px。
fn rail_top(metrics: &Metrics) -> f32 {
    let s = metrics.scale();
    chevron_top(metrics) + (CHEVRON + RAIL_GAP) * s
}

/// 棋盘单元的基准宽度:右侧给控制轨让位,余量先按四列均分。
fn cell_width(width: f32, s: f32) -> f32 {
    (rail_left(width, s) - PAD_X * s - (GRID_COLS as f32 - 1.0) * GAP * s) / GRID_COLS as f32
}

fn grid_layout(spec: &PanelSpec) -> GridLayout {
    GridLayout::new(
        spec.items
            .iter()
            .map(|item| item.text.as_str())
            .chain(spec.grid.iter().map(|item| item.text.as_str())),
    )
}

/// 当前视口的候选格,与点击和方向键共用同一套跨格规则。
pub fn grid_cells(spec: &PanelSpec, metrics: &Metrics, _measure: &dyn Measure) -> Vec<Rect> {
    grid_layout(spec).rects(metrics)
}

/// 棋盘一格里文字的矩形:左右各让出 [`GRID_TEXT_PAD`],纵向占满格。
/// 绘制与截断共用这一份,格子里的字不会一处按 8px、一处按常量算。
fn grid_text_rect(rect: Rect, s: f32) -> Rect {
    Rect::from_xywh(
        rect.left + GRID_TEXT_PAD * s,
        rect.top,
        (rect.width() - 2.0 * GRID_TEXT_PAD * s).max(1.0),
        rect.height(),
    )
}

/// 竖排一行一条的矩形。
fn column_rects(spec: &PanelSpec, metrics: &Metrics, width: f32) -> Vec<Rect> {
    let s = scale_of(metrics);
    let box_width = width - COL_PAD_X * 2.0 * s;
    spec.items
        .iter()
        .enumerate()
        .map(|(index, _)| {
            Rect::from_xywh(
                COL_PAD_X * s,
                row_top(index, metrics),
                box_width,
                metrics.visual_row(),
            )
        })
        .collect()
}

/// 候选行的布局矩形(画布坐标);绘制与命中测试共用,所指即所画。
pub fn item_rects(spec: &PanelSpec, metrics: &Metrics, measure: &dyn Measure) -> Vec<Rect> {
    let width = panel_width(spec, metrics, measure);
    if spec.is_strip() {
        strip_rects(spec, metrics, measure, width)
    } else if matches!(spec.layout, Layout::Column) {
        column_rects(spec, metrics, width)
    } else {
        let cells = grid_cells(spec, metrics, measure);
        cells[..spec.items.len().min(cells.len())].to_vec()
    }
}

/// 展开棋盘的页外候选格;只有展开形态非空。
pub fn grid_rects(spec: &PanelSpec, metrics: &Metrics, measure: &dyn Measure) -> Vec<Rect> {
    if spec.is_strip() || matches!(spec.layout, Layout::Column) {
        return Vec::new();
    }
    let cells = grid_cells(spec, metrics, measure);
    cells[spec.items.len().min(cells.len())..].to_vec()
}

/// 展开棋盘的右侧控制轨:收起钮与滚动条共用的一条竖槽。
pub fn rail_rect(
    spec: &PanelSpec,
    metrics: &Metrics,
    measure: &dyn Measure,
    height: f32,
) -> Option<Rect> {
    if !spec.expand || matches!(spec.layout, Layout::Column) {
        return None;
    }
    spec.scroll.filter(|scroll| scroll.len > scroll.cap)?;
    let s = scale_of(metrics);
    let cap = chevron_rect(spec, metrics, measure)?;
    Some(Rect::from_xywh(
        cap.left,
        PAD_Y * s,
        cap.width(),
        (height - PAD_Y * 2.0 * s).max(0.0),
    ))
}

/// 条尾 ⌄ 按钮的矩形;竖排没有它。展开态位置不变,成为控制轨的顶帽,
/// 轨道从它下缘向下延伸。
pub fn chevron_rect(spec: &PanelSpec, metrics: &Metrics, measure: &dyn Measure) -> Option<Rect> {
    if matches!(spec.layout, Layout::Column) {
        return None;
    }
    let width = panel_width(spec, metrics, measure);
    let s = scale_of(metrics);
    let size = CHEVRON * s;
    // 收起态的条尾按钮与展开态的控制轨共用同一条竖线(见 [`rail_left`]),
    // 形变时圆心不动。
    let x = rail_left(width, s);
    let y = chevron_top(metrics);
    Some(Rect::from_xywh(x, y, size, size))
}

/// 展开箭头相对收起箭头的转角:⌄ (0)↔ ⌃ (π)。`chevron_points` 与
/// 逐帧形变的绘制都用这一份,不各自写一遍。
pub fn chevron_turn(expand: bool) -> f32 {
    if expand { std::f32::consts::PI } else { 0.0 }
}

/// 条尾箭头的矢量折线(三点);几何居中在按钮矩形里,不依赖字体字形
/// 墨迹在行盒里的位置(⌄ 字形天然偏低)。`expand` 时换成 ⌃。
pub fn chevron_points(rect: Rect, expand: bool, s: f32) -> [Point; 3] {
    chevron_points_turn(rect, chevron_turn(expand), s)
}

/// 按角度旋转的箭头;展开形变时由 ⌄ 连续转到 ⌃,不跳帧。
pub fn chevron_points_turn(rect: Rect, turn: f32, s: f32) -> [Point; 3] {
    let (cx, cy) = (rect.center_x(), rect.center_y());
    // 展开态的格子是 30px,圆钮更大,箭头按比例放大,免得在大钮里显得小。
    let k = (rect.height() / (CHEVRON * s)).clamp(1.0, 1.4);
    let (a, b) = (4.5 * s * k, 2.5 * s * k);
    let (sin, cos) = turn.sin_cos();
    [(cx - a, cy - b), (cx, cy + b), (cx + a, cy - b)].map(|(x, y)| {
        let (dx, dy) = (x - cx, y - cy);
        Point::new(cx + dx * cos - dy * sin, cy + dx * sin + dy * cos)
    })
}

/// 窗口宽度:固定条恒定,展开棋盘也恒定(格子在固定行区内再分配);
/// 竖排按最宽内容估,翻页时不来回跳。
pub fn panel_width(spec: &PanelSpec, metrics: &Metrics, measure: &dyn Measure) -> f32 {
    let s = scale_of(metrics);
    // 展开态是棋盘:宽度固定,候选超宽按格截断,窗口不会随内容伸缩。
    // 设置页拉长条宽时 spec.width 已是缩放后的目标宽度。
    if !matches!(spec.layout, Layout::Column) {
        if spec.width > 0.0 {
            return spec.width;
        }
        return STRIP_W * s;
    }
    let widest = widest_row(
        spec.items
            .iter()
            .map(|item| (item.text.as_str(), item.hint.as_str())),
        metrics,
        measure,
    );
    clamp_column_width((widest + 18.0 * s).max(spec.width), s)
}

/// 竖排里最宽一条候选的自然宽。
fn widest_row<'a>(
    items: impl Iterator<Item = (&'a str, &'a str)>,
    metrics: &Metrics,
    measure: &dyn Measure,
) -> f32 {
    items
        .map(|(text, hint)| item_row_width(text, hint, metrics, measure))
        .fold(0.0, f32::max)
}

/// 竖排宽度的上下限:再窄序号与文字挤不开,再宽会横跨半个屏。
fn clamp_column_width(width: f32, s: f32) -> f32 {
    width.clamp(PANEL_WIDTH_MIN * s, PANEL_WIDTH_MAX * s)
}

/// 窗口高度;公式:`PAD_Y + 行距 ×(行数−1) + 行高 + PAD_Y`。
/// 末行后面没有行间距,所以行区按「行距 ×(行数−1) + 行高」算。
pub fn panel_height(spec: &PanelSpec, metrics: &Metrics, measure: &dyn Measure) -> f32 {
    rows_height(layout_rows(spec, metrics, measure), metrics)
}

/// 给定行数的面板高度;设置页按最大排版预估舞台大小也用它。
pub fn rows_height(rows: usize, metrics: &Metrics) -> f32 {
    let s = scale_of(metrics);
    if rows == 0 {
        return PAD_Y * 2.0 * s;
    }
    PAD_Y * s + (rows as f32 - 1.0) * metrics.row + metrics.visual_row() + PAD_Y * s
}

/// 竖排宽度估测:全量候选取最宽一条的自然宽,加面板留白并夹进
/// [360, 680]。输入是 `(候选, 注音)` 迭代器,调用方不必拼 Item。
pub fn measure_items_width<'a>(
    items: impl Iterator<Item = (&'a str, &'a str)>,
    metrics: &Metrics,
    measure: &dyn Measure,
) -> f32 {
    let s = scale_of(metrics);
    clamp_column_width(widest_row(items, metrics, measure) + 18.0 * s, s)
}

/// 候选占几行。固定条恒为一行,竖排一行一条,棋盘按跨格后的实际行数。
pub fn layout_rows(spec: &PanelSpec, _metrics: &Metrics, _measure: &dyn Measure) -> usize {
    if spec.is_strip() {
        return usize::from(!spec.items.is_empty());
    }
    if matches!(spec.layout, Layout::Column) {
        return spec.items.len();
    }
    spec.scroll.map_or_else(
        || grid_layout(spec).row_count(),
        |scroll| scroll.len.min(scroll.cap),
    )
}

/// 鼠标位置(画布坐标)→ 命中区域。
pub fn hit_test(spec: &PanelSpec, metrics: &Metrics, measure: &dyn Measure, x: f32, y: f32) -> Hit {
    if let Some(rect) = chevron_rect(spec, metrics, measure)
        && rect.contains(x, y)
    {
        return Hit::Expand;
    }
    for (index, rect) in item_rects(spec, metrics, measure).iter().enumerate() {
        if rect.contains(x, y) {
            return Hit::Item(index);
        }
    }
    for (cell, rect) in spec.grid.iter().zip(grid_rects(spec, metrics, measure)) {
        if rect.contains(x, y) {
            return Hit::GridItem(cell.index);
        }
    }
    Hit::Nothing
}

/// 菜单高度:上下内边距 4 + 两行 26 + 行间距 2,加边框。
pub fn menu_height(metrics: &Metrics) -> f32 {
    64.0 * scale_of(metrics)
}

/// 菜单命中:返回菜单项下标(0=置顶, 1=降权);菜单外与行间空隙返回 None。
pub fn menu_hit(x: f32, y: f32, metrics: &Metrics, mx: f32, my: f32) -> Option<usize> {
    let s = scale_of(metrics);
    if mx < x || mx >= x + 116.0 * s || my < y || my >= y + menu_height(metrics) {
        return None;
    }
    let rel = my - y - 4.0 * s;
    if rel < 26.0 * s {
        Some(0)
    } else if rel >= 28.0 * s && rel < 54.0 * s {
        Some(1)
    } else {
        None
    }
}

mod draw;
#[cfg(test)]
mod property_tests;
#[cfg(test)]
mod tests;

pub use draw::{Frame, Surface, draw, draw_with_items};
