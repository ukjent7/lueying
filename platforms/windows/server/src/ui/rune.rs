//! 候选窗:Rune overlay 承载窗口、玻璃与输入;布局、命中与分页语义
//! 仍来自 `lueying_render::panel`,摆位共用 `ui::place`。
//!
//! 玻璃走自捕获背板:逐帧 BitBlt 窗口区的桌面像素作为背景图,面板
//! `backdrop_blur` 出磨砂玻璃;瓷面不透明、不抓背板,只画石墨胎体、
//! 轻釉面与描边。「动态效果」关掉时回退实底主题。窗口
//! 移动、隐藏与淡出全走 Rune 的 OverlayHandle;管道线程经版本号 +
//! `kick()` 唤醒本线程,鼠标回落事件经 `OverlayHandle::send_pointer` 注入
//! Rune 自己的命中/悬停/按下/拖动管线。
//!
//! placement 的 Rect 相对主屏原点(主屏缩放换算);尺寸与内容按光标
//! 所在屏的缩放走。混合 DPI 副屏上的渲染锐度是已知限制,主屏与等比
//! 多屏下位置、尺寸、内容三者一致。

use std::cell::RefCell;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use lueying_protocol::{Request, SessionView};
use lueying_render::panel::{self, Item, Layout, Measure, Metrics, PanelSpec, Rect};
use rune::tok::motion;
use rune::{
    Align, App, AppSpec, Color, Cursor, Edge, El, OverlayHandle, OverlayInput, OverlayOptions,
    OverlayPlacement, OverlaySpec, OverlaySupport, Pixels, Side, Spring, TextStyle, Transition, Tx,
    anchor_rect, col, el, text,
};
use rune_text::TextSystem;

use lueying_server::candidate_panel::GlassInk;
use lueying_server::config::{UiLayout, UiMaterial};

use crate::imp;
use crate::ui::place;

// 与设置页候选预览共用同一份 CJK 墨迹基准(lueying_render::panel::ink_y)。
pub(super) use lueying_render::panel::ink_y;

mod placement;
mod sentence_diff;
#[cfg(debug_assertions)]
mod snap;
mod view;

pub(crate) use placement::capture_pad;
pub(super) use placement::placement_rect;
use placement::{CaretHold, GlassCollapse, Placement, capture_backdrop, park, place};
#[cfg(debug_assertions)]
pub(crate) use snap::{MotionKind, snap, snap_motion};
use view::view;

/// 活背板的重捕节奏(~30fps):背景变动跟随,再高肉眼无感只费电。
const LIVE_TICK: Duration = Duration::from_millis(33);
/// 外壳 SETTLE 弹簧收尾前,收起时先沿用上一张更大的背板光学。
const GLASS_COLLAPSE_HOLD: f64 = 0.45;
/// 捕获排除失败后的低频复查;没有新能力就不做 BitBlt。
const CAPTURE_RETRY: Duration = Duration::from_secs(1);
/// 候选文字最大宽度(逻辑像素):窗口宽度减去页码与翻页箭头的空间。
const MAX_TEXT_WIDTH: f32 = 490.0;
/// 组合结束后的淡出时长;期间沿用最后一份内容并让鼠标穿透。
const HIDE_FADE: Duration = Duration::from_millis(90);
/// 可疑左移光标的复核窗口:盖过两帧,期间有更新的报告就作废。
const CARET_HOLD: Duration = Duration::from_millis(40);

/// 测宽的内部放大倍数:measure 结果按设备像素取整,放大可拿到亚点精度。
const MEASURE_SCALE: f32 = 4.0;
/// 横排窗口的逻辑高度:恒等于展开棋盘的高度(条贴光标侧,其余透明穿透)。
const WRAP_WINDOW_H: f32 = 210.0;

/// 常驻的 overlay 句柄;别的线程靠它改状态、注入鼠标与唤醒。
static HANDLE: OnceLock<OverlayHandle<Candidate>> = OnceLock::new();

/// 候选窗的存在状态;截止时刻只在淡出中有效。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Presence {
    /// 无淡出挂起;显示与否由窗口可见性与冻结内容决定。
    #[default]
    Idle,
    /// 原生 alpha 淡出进行中,到期停靠;期间沿用冻结内容并让鼠标穿透。
    FadingOut(f64),
}

/// 右键菜单状态;悬停槽位只在打开时有效。
#[derive(Clone, Debug, Default, PartialEq)]
enum Menu {
    #[default]
    Closed,
    /// (全局候选序号, 行文本)。行文本变了菜单自动失效。
    Open { gidx: usize, text: String },
}

/// 候选窗的动画与交互状态;全部归 Rune 的事件线程所有。
#[derive(Default)]
struct Fx {
    /// 淡出状态;期间沿用最后一份内容并让鼠标穿透。
    presence: Presence,
    /// 最后一份组合内容;淡出期间冻结,平时跟最新一帧。与引擎的
    /// 发布队列同住一份 Arc,不逐帧克隆候选列表。
    last: Option<Arc<imp::Published>>,
    /// 固定条翻页的页级 key;换页时递增,让旧页整体退出、新页整体进入。
    page_epoch: u64,
    /// 本次摆位(窗口+面板,屏幕物理像素);总是整体赋值。
    placement: Placement,
    /// 本次组合里候选窗在光标上方还是下方;同一次组合内保持不变。
    above: Option<bool>,
    /// 系统「减少动态效果」;开启后全部动效走终态。
    reduce: bool,
    /// 页内悬停候选。
    hover: Option<usize>,
    scroll_drag: Option<ScrollDrag>,
    /// 右键菜单状态。
    menu: Menu,
    /// 本次组合的起点;外观扩展的时钟从这儿算。
    since: Option<f64>,
    /// 本帧的逻辑钟(poll 的 t,秒):选中胶囊积分、淡出进度、捕获节流
    /// 同走一口钟,headless 下与虚拟时钟一致,不再各摸各的墙钟。
    now: f64,
    /// 收起保持:过期时间、该次提交的窗口矩形与收起前的大采样区;
    /// 区内背板照常直播。
    glass_collapse: Option<GlassCollapse>,
    /// 挂起中的可疑光标:锚点左移的报告挂一拍复核,到期无人覆盖才应用。
    caret_hold: Option<CaretHold>,
    /// 当前摆位所属活动会话;跨会话绝不能继承挂起。
    session: Option<u64>,
    /// 上一份内容的 sel 矩形(逻辑点,面板本地);比 view 数据可靠——
    /// 「我→我们」这类纯文字替换也会让胶囊变宽,view.highlight 不变。
    sel_rect: Option<Rect>,
    /// 胶囊还盖着上一格时,那一格继续抬在蓝底上面(全局序号,到期)。
    /// 一换高亮就放下的话,不透明胶囊会先把字盖没,看起来闪一下。
    lifted: Option<(usize, f64)>,
    /// 形态切换提交:控件同帧落位,共享格子与胶囊继续走各自的矩形弹簧。
    form_changed: bool,
    sentence_reveal: sentence_diff::Reveal,
}

struct ScrollDrag {
    /// 指针和滑块顶部的距离，保持按住的位置。
    grab: f32,
    /// 面板本地坐标，拖动中的滑块位置不受换行取整影响。
    top: f32,
}

impl ScrollDrag {
    fn move_to(&mut self, y: f32, track: Rect, thumb: Rect) {
        self.top = (y - self.grab).clamp(track.top, track.bottom - thumb.height());
    }
}

/// 棋盘滑块的果冻弹簧:后缘(相对行进方向,下行是上沿)走更慢的
/// 欠阻尼弹簧——行进中它滞后,滑块被拉长;前缘停稳后它才过冲,
/// 就是撞击那瞬的单边压缩,随后回弹复圆。后缘若比前缘快,行进中
/// 就会提前过冲,变成「两边往中间挤」。交给元素布局动画
/// (rt.animating 车道)跑,帧必到,不押在会被 overlay 宿主滤掉
/// 的定时器唤醒上。
const THUMB_LEAD: rune::Spring = rune::Spring::new(0.30, 0.0);
const THUMB_TRAIL: rune::Spring = rune::Spring::new(0.50, 0.5);

impl Fx {
    fn clear(&mut self) {
        *self = Fx::default();
    }

    fn fading(&self) -> bool {
        matches!(self.presence, Presence::FadingOut(_))
    }
}

/// 0..1 的动画进度;已过期钳到 1。
fn progress(total: Duration, end: f64, now: f64) -> f32 {
    let remain = Duration::from_secs_f64((end - now).max(0.0));
    (1.0 - remain.as_secs_f32() / total.as_secs_f32()).clamp(0.0, 1.0)
}

fn ease_out_quint(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(5)
}

use lueying_server::candidate_panel::Look;

/// 最近一帧的绘制几何;命中测试与控件树共用,保证所指即所画。
struct Geom {
    spec: PanelSpec,
    grid_layout: Option<panel::GridLayout>,
    grid_cells: Vec<Rect>,
    grid_labels: Vec<sentence_diff::GridLabel>,
    grid_scrolled: bool,
    metrics: Metrics,
    /// 布局宽高(逻辑点)。
    width: f32,
    height: f32,
    /// 固定条按内容自适应放下的条数;变化时回喂引擎当页大小。
    fit: usize,
}

/// 候选窗 overlay 的状态;Rune 每帧从它重建控件树。
struct Candidate {
    state: Arc<imp::State>,
    fx: Fx,
    /// 文本测量;候选条的自然宽度在显示前就要量好。
    ink: RefCell<TextSystem>,
    /// 玻璃背板:流式像素通道,用 `Pixels::replace` 原地换桌面像素。
    backdrop: Option<Pixels>,
    backdrop_read: Option<(f64, (i32, i32, i32, i32))>,
    /// 上一帧 `Pixels::replace` 返回的旧 buffer,交给下一次抓屏复用。
    backdrop_spare: Vec<u8>,
    /// 玻璃棱缘光的环境亮度:抓屏外扩环的桌面实采均值 0..1,随背板
    /// 一起更新;没有来源时保持中灰兜底,不凭空上光。
    glass_env: f32,
    /// 面板内部背板的分区亮度;只驱动候选字墨色,不驱动 rim。
    glass_ink: GlassInk,
    /// 外观扩展的主题色覆盖;None 用系统主题。
    script_accent: Option<u32>,
    /// 上一次见到的视图版本号。
    version: u64,
    /// 候选窗材质;配置重载后随版本号生效。
    material: UiMaterial,
    /// 玻璃磨砂程度 0..=1;高透到磨砂连续可调。
    frost: f32,
    /// 配置里的主题色下标;变化时让调色板用弹簧渐变过去。
    accent: usize,
    /// 当前系统外观;约 1 秒复查,变化即让 view 重跑(即使没有背板要清)。
    appearance: lueying_server::theme::Appearance,
    /// 系统透明效果开关;关闭时玻璃退实底,黑瓷实底照常。
    transparency: bool,
    /// 私密字段标记;只影响扩展发布,绘制照常。
    private: bool,
    visible: bool,
    /// 光标屏缩放;placement 与内容共用。
    scale: f32,
    /// 最近一次摆位算出的几何。
    geom: Option<Geom>,
    sent: Option<lueying_ext::proto::candidate::CandidateState>,
    /// 组合序号:每次新组合 +1,编进 matched id——匹配只在同一
    /// 次组合内成立,上一次组合里还活着的元素拿不到它的飞行起点。
    comp: u64,
}

impl Candidate {
    fn with_state(state: Arc<imp::State>) -> Self {
        Self {
            state,
            fx: Fx::default(),
            ink: RefCell::new(TextSystem::new(&[], ("Noto Sans SC", "Noto Sans SC"))),
            backdrop: None,
            backdrop_read: None,
            backdrop_spare: Vec::new(),
            glass_env: 0.5,
            glass_ink: GlassInk::default(),
            script_accent: None,
            version: 0,
            material: UiMaterial::Glass,
            frost: 0.0,
            accent: 0,
            appearance: lueying_server::theme::Appearance::of_system(),
            transparency: lueying_server::theme::transparency_enabled(),
            private: false,
            visible: false,
            scale: 1.0,
            geom: None,
            sent: None,
            comp: 0,
        }
    }

    /// 命中交互是否可用:激活会话且候选窗在显示。
    fn interactive(&self) -> bool {
        self.state.active.get() != 0
            && self
                .state
                .active_published()
                .is_some_and(|published| published.composing && !published.host_draws)
    }

    /// 弹性动效开关;配置重载后立即生效。
    fn effects(&self) -> bool {
        self.state
            .config
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .effects
    }

    /// 玻璃背板是否启用:动态效果开着、系统允许透明且系统没接管外观。
    fn glass_wanted(&self, high_contrast: bool) -> bool {
        !high_contrast && self.effects() && self.transparency
    }

    fn live_glass(&self, high_contrast: bool) -> bool {
        !self.private
            && self.material.is_glass()
            && self.visible
            && !self.fx.fading()
            && self.glass_wanted(high_contrast)
    }

    /// 丢弃玻璃画面与原始背板;采样失败时保留读时刻,下一拍继续重试。
    fn drop_backdrop(&mut self) -> bool {
        self.fx.glass_collapse = None;
        self.glass_ink = Default::default();
        let changed = self.backdrop.take().is_some();
        self.backdrop_spare.clear();
        changed
    }

    /// 组合结束后的外观时钟;减少动态效果时恒为 1。
    fn clock(&self, now: f64) -> f32 {
        if self.fx.reduce {
            return 1.0;
        }
        self.fx
            .since
            .map_or(1.0, |start| (now - start).max(0.0) as f32)
    }

    /// 淡出分支的进度;静止恒为 1。
    fn anim(&self, now: f64) -> f32 {
        match self.fx.presence {
            Presence::FadingOut(end) => ease_out_quint(progress(HIDE_FADE, end, now)).max(0.001),
            Presence::Idle => 1.0,
        }
    }

    /// 当前页在候选列表里的起点(全局序号);条内槽位与全局序号互算用。
    fn page_start(&self) -> usize {
        self.fx.last.as_ref().map_or(0, |last| {
            panel::page_bounds(
                last.view.page,
                last.view.page_size,
                last.view.candidates.len(),
            )
            .start
        })
    }

    /// 量一段文字在给定字号下的宽(逻辑点)。
    fn text_width(&self, text: &str, size: f32) -> f32 {
        let mut ink = self.ink.borrow_mut();
        ink.measure(text, TextStyle::new(size, 400.0), MEASURE_SCALE)
            .0
    }
}

impl Measure for Candidate {
    fn width(&self, text: &str, size: f32) -> f32 {
        self.text_width(text, size)
    }
}

/// 0xRRGGBB → Rune 颜色(线性 sRGB);转换共享一份,见 theme::srgb。
fn rgb(v: u32) -> Color {
    lueying_server::theme::srgb(v)
}

/// 0xRRGGBB + 线性透明度。
fn rgba(v: u32, a: f32) -> Color {
    lueying_server::theme::srgb_alpha(v, a)
}

/// 旧画布的 8bit alpha → 0..1。
fn tint(v: u32, alpha: u8) -> Color {
    rgba(v, f32::from(alpha) / 255.0)
}

/// 当前帧的调色板:玻璃复用共享的烟熏玻璃墨色,瓷换共享黑瓷胎体,
/// 实底跟系统主题。高对比度一律让位系统色,材质的墨色覆盖全部跳过。
fn palette_of(s: &Candidate, accent: usize, high_contrast: bool) -> panel::Palette {
    lueying_server::candidate_panel::palette(s.material, accent, s.script_accent, high_contrast)
}

/// 入口:建 Rune 应用与 overlay;事件循环不返回。
pub(crate) fn run(state: Arc<imp::State>) {
    let spec = AppSpec {
        families: ("Noto Sans SC", "Noto Sans SC"),
        ..AppSpec::new(
            "lueying-rune-candidate",
            (480.0, WRAP_WINDOW_H),
            || (),
            |_: &(), _| rune::el(),
        )
    };
    let mut app = App::new(spec).windowless().keep_running();
    // overlay 的窗口标题用独立名,把「lueying-candidate」让给界面线程的
    // 消息桥;TSF 宿主按标题找窗,同名会找到置顶的候选窗本体。
    let mut overlay = OverlaySpec::new("lueying-rune-candidate", (480.0, WRAP_WINDOW_H), view);
    overlay.interactive = true;
    let (x, y) = place::park_point();
    let ((ox, oy), ps) = place::primary_basis();
    let overlay = overlay
        .options(OverlayOptions {
            placement: Some(OverlayPlacement::Rect {
                x: (x - ox) as f32 / ps,
                y: (y - oy) as f32 / ps,
                width: 480.0,
                height: WRAP_WINDOW_H,
            }),
            keys: rune::KeyPolicy::None,
            // 只有标了 hit 的面板区域拦指针;条外透明区原生穿透给宿主。
            input: OverlayInput::Regions,
            exclude_from_capture: true,
            ..Default::default()
        })
        // Retain one candidate surface across compositions; park() shrinks the hidden backing to a pixel so the previous grid cannot reappear on reveal.
        // 液态玻璃的光学 compositor:lens 折射/色散/frost 走 rune-fx 原生着色器。
        .compositor(super::lens::LensFx::new())
        .poll(poll);
    let handle = app.overlay(overlay, Candidate::with_state(state.clone()));
    let _ = HANDLE.set(handle);
    // 模式徽标:同一 App 的第二个 overlay,隐藏期不占窗口与表面。
    super::badge::register(&mut app, Arc::clone(&state));
    // 工具栏:第三个 overlay;宿主选择面板:普通窗口,按需打开。
    // 两者的状态字与请求都经各自的 poll 读取,管道线程只管叫醒。
    super::toolbar::register(&mut app, Arc::clone(&state));
    let picker_jobs = super::picker::install(&state);
    let (picker_app, picker_window) = app.window(super::picker::window_spec(picker_jobs));
    super::picker::attach(picker_app, picker_window);
    app.run();
}

/// AppSpec 必填的 init 占位:快照/动效 harness 由 `App::init` 覆盖,永不执行。
#[cfg(debug_assertions)]
fn dead_init() -> Candidate {
    unreachable!("App::init 已接管状态构建")
}

/// 管道线程要叫醒候选窗时调用;overlay 起来之前是空操作。
pub(crate) fn kick() {
    if let Some(handle) = HANDLE.get() {
        handle.update(|_: &mut Candidate, _| {});
    }
}

/// 屏幕物理像素 → overlay 本地逻辑点;overlay 隐藏/未建好时为 None。
pub(crate) fn pointer_local(screen: (i32, i32)) -> Option<(f32, f32)> {
    HANDLE.get()?.screen_to_local(screen)
}

/// 把外部指针事件送进 Rune 原生命中管线;overlay 起来之前丢弃。
pub(crate) fn send_pointer(event: rune::PointerInput) {
    if let Some(handle) = HANDLE.get() {
        handle.send_pointer(event);
    }
}

/// 每帧开头跑一次:补丁、版本、摆位、活背板,并决定下一次唤醒。
fn poll(s: &mut Candidate, now: f64, tx: &mut Tx) -> bool {
    // 全窗一口钟:poll 的 t 是 Rune 帧钟,view 里所有采样都读它。
    s.fx.now = now;
    let mut changed = false;
    if s.fx.lifted.is_some_and(|(_, until)| now >= until) {
        s.fx.lifted = None;
        changed = true;
    }
    // client_area_animation 约 1 秒缓存;可见窗口每秒复查一次,运行中
    // 就能响应系统偏好。减动效与配置里的 effects 一起喂给 Rune。
    let reduce = !lueying_server::theme::client_area_animation();
    if s.fx.reduce != reduce {
        s.fx.reduce = reduce;
        changed = true;
    }
    let appearance = lueying_server::theme::Appearance::of_system();
    // 外观变化本身就让 view 重跑:哪怕当前没有旧背板需要清,墨色与
    // 高对比度的分流也必须重新提交。
    if appearance != s.appearance {
        s.appearance = appearance;
        changed = true;
    }
    let transparency = lueying_server::theme::transparency_enabled();
    if transparency != s.transparency {
        s.transparency = transparency;
        changed = true;
    }
    let high_contrast = matches!(
        s.appearance,
        lueying_server::theme::Appearance::HighContrast
    );
    // 私密判定在任何屏幕采样之前:活动会话一旦转私密,已经抓到的
    // 背板立刻作废,不能等到下一次 place 才停采。
    let private = s
        .state
        .active_published()
        .is_some_and(|published| published.private);
    if private != s.private {
        s.private = private;
        changed = true;
    }
    // 即时档由同一份判定驱动 place 与选中物理,避免两处口径漂移。
    let instant_motion = high_contrast || s.fx.reduce || !s.effects();
    // 外观补丁:晚到的旧补丁直接丢;主题色变了就重绘,颜色用弹簧渐变过去。
    if let Some((seq, patch)) = s.state.ext.take_patch()
        && seq >= s.state.ext.scene_seq()
    {
        let accent = patch.and_then(|patch| patch.accent);
        if accent != s.script_accent {
            s.script_accent = accent;
            tx.color_motion(motion::CALM);
        }
    }
    let version = s.state.version.load(Ordering::Acquire);
    let version_changed = version != s.version;
    let hold_due =
        s.fx.caret_hold
            .is_some_and(|hold| now >= hold.at + CARET_HOLD.as_secs_f64());
    if version_changed || hold_due {
        if version_changed {
            s.version = version;
            let cfg = s.state.config.read().unwrap_or_else(|p| p.into_inner());
            let material = cfg.ui_material;
            let frost = cfg.ui_glass_frost.clamp(0.0, 1.0);
            let accent = cfg.ui_accent;
            drop(cfg);
            // 配置换了外观:调色板与材质参数走官方的主题变化弹簧渐变过去。
            if s.material != material || s.frost != frost || s.accent != accent {
                s.material = material;
                s.frost = frost;
                s.accent = accent;
                tx.color_motion(motion::CALM);
            }
        }
        place(s, tx, instant_motion);
        // The standalone measurer is not driven by Runtime's layout commits.
        s.ink.get_mut().end_commit();
        changed = true;
    }
    // 淡出到期停靠;摆位时已排好这一次唤醒。
    if matches!(s.fx.presence, Presence::FadingOut(end) if now >= end) {
        s.fx.clear();
        park(s);
        return true;
    }
    if !s.fx.fading() {
        changed |= s.fx.sentence_reveal.step(
            sentence_diff::RevealEvent::Tick {
                now,
                instant: instant_motion,
            },
            tx,
        );
    }
    if s.live_glass(high_contrast) {
        let rect = s.fx.placement.panel;
        if s.backdrop_read
            .is_none_or(|(last, area)| area != rect || now - last >= LIVE_TICK.as_secs_f64())
        {
            s.backdrop_read = Some((now, rect));
            // 捕获排除未明确可用就不 BitBlt;没有新能力时只按窗口节流
            // 复查,旧截图立即作废,绝不把候选窗自己录进背板。
            if super::material::desktop_capture_ready(HANDLE.get()) {
                changed |= capture_backdrop(s);
            } else {
                changed |= s.drop_backdrop();
            }
        }
        if let Some((last, _)) = s.backdrop_read {
            let failed = matches!(
                HANDLE.get().map(OverlayHandle::capture_exclusion),
                Some(OverlaySupport::Failed | OverlaySupport::Unsupported)
            );
            tx.wake_at(
                last + if failed {
                    CAPTURE_RETRY.as_secs_f64()
                } else {
                    LIVE_TICK.as_secs_f64()
                },
            );
        }
    } else if s.private || !s.glass_wanted(high_contrast) || !s.material.is_glass() {
        s.backdrop_read = None;
        changed |= s.drop_backdrop();
    }
    // 可见窗口每秒复查外观/透明/减动效;隐藏后不常驻轮询。
    if s.visible {
        tx.wake_after(Duration::from_secs(1));
    }
    changed
}

/// 选中槽的目标矩形(面板本地逻辑点);胶囊弹簧的目标与命中/布局
/// 共用同一份 panel 计算。
fn sel_rect_of(s: &Candidate, geom: &Geom) -> Option<Rect> {
    let meas: &dyn Measure = s;
    if geom.spec.expand && matches!(geom.spec.layout, Layout::Wrap) {
        geom.spec
            .grid
            .iter()
            .zip(&geom.grid_cells)
            .find(|(c, _)| c.selected)
            .map(|(_, r)| *r)
    } else {
        lueying_server::candidate_panel::selected_rect(&geom.spec, &geom.metrics, meas)
    }
}

impl Candidate {
    /// 发一条服务端请求;回落宿主没有 TSF 的 Sync,点完当场注入。
    fn request(&self, req: Request) {
        let _ = imp::handle(&self.state, req);
        imp::fallback::flush(&self.state);
    }

    fn pick_slot(&mut self, slot: usize) {
        if !self.interactive() {
            return;
        }
        let session = self.state.active.get();
        if self.state.v1.is_some() {
            if let Some(last) = &self.fx.last {
                self.request(Request::PickAt {
                    session,
                    slot,
                    publication_revision: last.view.publication_revision,
                });
            }
        } else {
            self.request(Request::Pick { session, slot });
        }
    }

    fn pick_index(&mut self, index: usize) {
        if !self.interactive() {
            return;
        }
        let session = self.state.active.get();
        if self.state.v1.is_some() {
            if let Some(last) = &self.fx.last {
                self.request(Request::PickIndexAt {
                    session,
                    index,
                    publication_revision: last.view.publication_revision,
                });
            }
        } else {
            self.request(Request::PickIndex { session, index });
        }
    }

    fn expand_toggle(&mut self) {
        if !self.interactive() {
            return;
        }
        let session = self.state.active.get();
        self.request(Request::Expand { session });
    }

    /// 菜单项:全局候选序号取自菜单状态,展开棋盘里的页外行也能置顶/降权。
    fn menu_click(&mut self, item: usize) {
        if !self.interactive() {
            return;
        }
        let Menu::Open { gidx, .. } = self.fx.menu else {
            return;
        };
        let session = self.state.active.get();
        let req = if item == 0 {
            Request::PinIndex { session, gidx }
        } else {
            Request::DemoteIndex { session, gidx }
        };
        self.request(req);
        self.fx.menu = Menu::Closed;
    }

    fn scroll_to(&mut self, offset: usize) {
        let session = self.state.active.get();
        let _ = imp::handle(&self.state, Request::ScrollTo { session, offset });
    }

    /// 滚轮一档:固定条上滚轮展开棋盘,棋盘里滚轮翻整页。返回是否真的
    /// 消费了这一档:不可交互时让出,事件穿透给宿主。
    fn wheel_step(&mut self, step: i32) -> bool {
        if !self.interactive() {
            return false;
        }
        let session = self.state.active.get();
        let Some(published) = self.state.active_published() else {
            return false;
        };
        if let Some(nav) = published.readings {
            let Some(request) = nav.wheel(session, step) else {
                return false;
            };
            self.request(request);
            return true;
        }
        let (expanded, len) = (published.view.expanded, published.view.candidates.len());
        if len <= 1 {
            return false;
        }
        if expanded {
            self.request(Request::Page {
                session,
                delta: step,
            });
        } else {
            self.request(Request::Expand { session });
        }
        true
    }

    /// Rune 滚轮事件:dy 正是向下滚,翻到下一页。
    fn on_wheel_points(&mut self, dy: f32) -> bool {
        if dy == 0.0 {
            return false;
        }
        self.wheel_step(if dy > 0.0 { 1 } else { -1 })
    }

    /// 右键:固定条塞不下菜单,先切展开态,菜单一帧后锚在整词行上;
    /// 竖排与已展开的棋盘直接锚在命中行/格。
    fn on_secondary(&mut self, x: f32, y: f32) {
        if !self.interactive() {
            return;
        }
        let Some(geom) = &self.geom else {
            return;
        };
        let strip = geom.spec.is_strip();
        let gidx = if geom.spec.expand {
            geom.spec
                .grid
                .iter()
                .zip(&geom.grid_cells)
                .find(|(_, rect)| rect.contains(x, y))
                .map(|(cell, _)| cell.index)
        } else {
            match panel::hit_test(&geom.spec, &geom.metrics, self, x, y) {
                panel::Hit::Item(slot) => Some(self.page_start() + slot),
                _ => None,
            }
        };
        let Some(gidx) = gidx else {
            return;
        };
        let Some(text) = self
            .fx
            .last
            .as_ref()
            .and_then(|last| last.view.candidates.get(gidx))
        else {
            return;
        };
        let text = text.clone();
        if strip {
            let session = self.state.active.get();
            let _ = imp::handle(&self.state, Request::Expand { session });
        }
        self.fx.menu = Menu::Open { gidx, text };
    }

    /// 按下滚动条:滑块直接拖,轨道空白处跳转后继续拖。
    fn scroll_grab_at(&mut self, x: f32, y: f32, shown: Option<(f32, f32)>) -> bool {
        let plan = self.geom.as_ref().and_then(|geom| {
            let scroll = geom.spec.scroll?;
            let hit = panel::scrollbar_hit(scroll, geom.width, geom.height, &geom.metrics, x, y);
            let hit = hit?;
            let (track, thumb) =
                panel::scrollbar_rects(scroll, geom.width, geom.height, &geom.metrics, true)?;
            let (top, height) = shown.unwrap_or((thumb.top, thumb.height()));
            let on_thumb = if shown.is_some() {
                y >= top && y <= top + height
            } else {
                hit == panel::ScrollHit::Thumb
            };
            let mut drag = ScrollDrag {
                grab: if on_thumb {
                    y - top
                } else {
                    thumb.height() * 0.5
                },
                top: thumb.top,
            };
            drag.move_to(y, track, thumb);
            Some((drag, on_thumb))
        });
        let Some((drag, on_thumb)) = plan else {
            return false;
        };
        self.fx.scroll_drag = Some(drag);
        if !on_thumb {
            self.scroll_drag_to(y);
        }
        true
    }

    /// 拖动中把鼠标 y 换算成行对齐的 offset;变了就发请求。
    fn scroll_drag_to(&mut self, y: f32) {
        let plan = self.geom.as_ref().and_then(|geom| {
            let scroll = geom.spec.scroll?;
            let drag = self.fx.scroll_drag.as_mut()?;
            let (track, thumb) =
                panel::scrollbar_rects(scroll, geom.width, geom.height, &geom.metrics, true)?;
            drag.move_to(y, track, thumb);
            Some((
                panel::scrollbar_offset(
                    scroll,
                    geom.width,
                    geom.height,
                    &geom.metrics,
                    y,
                    Some(drag.grab),
                ),
                scroll.offset,
            ))
        });
        if let Some((row, current)) = plan
            && row != current
            && let Some(layout) = self
                .geom
                .as_ref()
                .and_then(|geom| geom.grid_layout.as_ref())
        {
            self.scroll_to(layout.offset_at_row(row));
        }
    }
}

/// 棋盘的一格:选中时垫同款实心主题色胶囊,文字在格内居中。
fn cell_el(
    s: &Candidate,
    geom: &Geom,
    look: &Look,
    candidate: &str,
    rect: Rect,
    selected: bool,
    index: usize,
    label: &sentence_diff::GridLabel,
) -> El {
    let cell = col()
        .absolute(rect.left, rect.top)
        .w(rect.width())
        .h(rect.height())
        .radius(rect.height() * 0.5)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(candidate.to_string())
        // key 持久身份:同一 comp/全局序号在条↔棋盘是同一格。正文不写进
        // key,换字只重挂字节点,格子本身留着跟胶囊一起伸缩。
        // 视口即时落位时,格子显式回到 animated 车道,与选中胶囊共用
        // SETTLE 矩形轨迹。transition 关闭,只在棋盘的槽位进出不留淡影。
        .key(format!("cell-{}-{index}", s.comp))
        .motion(motion::SETTLE)
        .transition(Transition::none())
        .press_on_down()
        .on_press(move |s: &mut Candidate| s.pick_index(index));
    // 滚动时整窗候选一起换行。新行直接落位,旧行也须同帧落位,
    // 否则各格的弹簧会把两行压在一处,新进来的字还会带柔焦淡入。
    let cell = if geom.grid_scrolled || s.fx.scroll_drag.is_some() {
        cell.instant_changes()
    } else {
        cell.animated_changes()
    };
    // 格子本身透明不可见;动画只搬矩形,不画额外出入场。
    // 与条侧同一结构(cell > 字):文字 key 两侧一致,节点跨翻转持久,
    // 跟随格子的矩形轨迹。居中用实测宽度,不走 row 的 grow。
    let ink = look.word_ink(selected, false);
    let mut cell = cell.child(
        text(label.text.clone())
            .absolute(label.x, ink_y(rect.height(), geom.metrics.text))
            .key(format!("word-{}-{index}-{candidate}", s.comp))
            .transition(lueying_server::candidate_panel::word_swap())
            .font(TextStyle::new(geom.metrics.text, 400.0))
            .color(ink)
            .a11y_hidden(),
    );
    if let Some((left, width)) = label.marker {
        let scale = geom.metrics.scale();
        let y = (rect.height() * 0.5 + panel::INK_HEIGHT * geom.metrics.text * 0.5 + scale)
            .min(rect.height() - 1.5 * scale);
        let mut cue = el()
            .key("sentence-diff")
            .absolute(left, y)
            .w(width)
            .h(scale)
            .radius(scale * 0.5)
            .fill(ink)
            .opacity(
                if matches!(s.fx.sentence_reveal, sentence_diff::Reveal::Waiting { .. })
                    && !look.high_contrast
                {
                    0.0
                } else if look.high_contrast {
                    1.0
                } else {
                    0.55
                },
            )
            .a11y_hidden();
        cue = if s.fx.sentence_reveal == sentence_diff::Reveal::Revealing && !look.high_contrast {
            cue.animated_changes()
                .frame_motion(Spring::NONE)
                .opacity_motion(rune::Curve::ease_in_out(0.16))
        } else {
            cue.instant_changes()
        }
        .transition(Transition::none());
        cell = cell.child(cue);
    }
    cell
}
