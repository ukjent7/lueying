//! 设置窗:Rune 承载页面,视觉与候选窗同一框架。页面模型在
//! `lueying_settings::settings::view`,这里负责窗口、控件与后台任务接线。
//!
//! 弹层(list / 多行文本 / 密钥 / 确认)都是主窗里的 scrim + 居中卡片,
//! 不开第二个 OS 窗口。`--selftest <报告路径>` 校验页面模型与控件树。

use std::cell::RefCell;
use std::path::Path;
use std::time::Duration;

use lueying_protocol::Request;
use rune::tok::motion;
use rune::{
    App, AppHandle, AppSpec, Color, Cursor, Cx, El, Live, ScrollSpec, TextEdit, TextStyle, Tx, col,
    el, row, text,
};
use rune_kit::{
    Button as KitButton, ButtonVariant, ControlSize, Kit, PaletteSeed, SegmentedControl, Slider,
    Switch, TextArea, TextInput, root,
};

use crate::ext_secret;
use crate::settings::actions;
use crate::settings::model::{self as model, ButtonKind, Control};
use crate::settings::view::{Action, ConsentState, Notice, PageColors, PageId};
use crate::settings::view::{Settings, UpdateState};
use crate::update::{self, Check, Release};
use lueying_render::panel::{self, Estimate, Item, Layout, Metrics, PanelSpec};
use lueying_server::accents::ACCENTS;
use lueying_server::config::{self, AppConfig};
use lueying_server::theme::{self, Colors};

#[path = "extension_store_view.rs"]
mod store;

/// 窗口状态:配置与平台侧数据;每次控件回调直接改它,下一帧自动反映。
#[derive(Default)]
struct Core {
    settings: Settings,
    /// 待安装的新版;检查更新成功后填入。
    release: Option<Release>,
}

#[derive(Default)]
enum Overlay {
    #[default]
    None,
    Extension(String),
    Picker {
        title: String,
        items: Vec<String>,
        action: PickerAction,
    },
    Secret {
        title: String,
        ext: String,
        key: String,
    },
    Text {
        title: String,
        path: std::path::PathBuf,
        kind: TextKind,
    },
    Confirm {
        title: String,
        message: String,
        action: ConfirmAction,
    },
}

#[derive(Clone, Copy)]
enum PickerAction {
    Script,
    AddApp,
}

#[derive(Clone)]
enum ConfirmAction {
    Install,
    /// 同意某个扩展后再选中它。
    Consent {
        id: String,
        name: String,
        index: usize,
    },
}

#[derive(Clone, Copy)]
enum TextKind {
    Phrases,
    Punct,
}

impl TextKind {
    fn path(self) -> Option<std::path::PathBuf> {
        match self {
            Self::Phrases => config::phrases_path(),
            Self::Punct => config::punct_path(),
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Phrases => "编辑自定义短语",
            Self::Punct => "编辑自定义标点",
        }
    }

    fn template(self) -> &'static str {
        match self {
            Self::Phrases => lueying_core::features::phrases::TEMPLATE,
            Self::Punct => config::PUNCT_TEMPLATE,
        }
    }
}

#[derive(Default)]
struct State {
    core: Core,
    /// 系统外观缓存;None 时视图回退到即时读取(测试/未初始化)。
    appearance: Option<theme::Appearance>,
    /// 系统「减少动态效果」缓存;None 时视图回退到框架快照。
    reduced_motion: Option<bool>,
    /// 系统偏好和背景装饰的下一次采样时间。
    next_poll_at: f64,
    /// 启动统计尚未落地;用户先导入词库时置 false,迟到的启动值不再覆盖。
    initial_groups_pending: bool,
    /// 搜索框编辑器;文字变化直接写回 `settings.search`。
    search: TextEdit,
    /// 密钥与文本编辑弹层共用的编辑器。
    secret: TextEdit,
    text: TextEdit,
    overlay: Overlay,
    downloading_extension: Option<&'static str>,
    /// 窗顶日月的实时位置/颜色;poll 只更新 Live,不重建整页。
    sky: Sky,
}

/// 窗顶日月的实时值。几何/颜色走 `Live`,poll 更新这些源时不重跑 view;
/// 只有跨过日出/日落切换日/月节点时才提交一次重绘。
struct Sky {
    disc: Live<[f32; 2]>,
    corona: Live<[f32; 2]>,
    craters: [Live<[f32; 2]>; 3],
    fill: Live<Color>,
    fade: Live<f32>,
    width: f32,
    base: f64,
    cycle: f64,
    is_day: bool,
}

impl Default for Sky {
    fn default() -> Self {
        let mut sky = Self {
            disc: Live::new([0.0; 2]),
            corona: Live::new([0.0; 2]),
            craters: std::array::from_fn(|_| Live::new([0.0; 2])),
            fill: Live::new(Color::TRANSPARENT),
            fade: Live::new(0.0),
            width: 950.0,
            base: 0.0,
            cycle: 0.0,
            is_day: true,
        };
        sky.base = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
            + std::env::var("LYSKY_SHIFT")
                .ok()
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0);
        let cycle = (sky.base % SKY_CYCLE) / SKY_CYCLE;
        sky.place(cycle);
        sky
    }
}

impl Sky {
    fn set_width(&mut self, width: f32) {
        if width > 0.0 && self.width != width {
            self.width = width;
            self.place(self.cycle);
        }
    }

    /// 按 app 时钟推进;只改 Live,不要求 view 重跑。
    fn advance(&mut self, now: f64) {
        let cycle = ((self.base + now) % SKY_CYCLE) / SKY_CYCLE;
        if (cycle - self.cycle).abs() > f64::EPSILON {
            self.place(cycle);
        }
    }

    fn place(&mut self, cycle: f64) {
        let is_day = cycle < 0.5;
        let p = ((cycle % 0.5) * 2.0) as f32;
        let elev = (std::f32::consts::PI * p).sin();
        let x0 = self.width * 0.07;
        let x1 = self.width * 0.90;
        let x = x0 + p * (x1 - x0) - SKY_D / 2.0;
        let y = 72.0 - elev * 40.0 - SKY_D / 2.0;
        let fade = elev.powf(0.6).clamp(0.0, 1.0);
        let hex = if is_day {
            let t = elev.powf(0.7);
            let ch = |shift: u32| -> u32 {
                let ca = ((0xff9a50u32 >> shift) & 0xff) as f32;
                let cb = ((0xffe9a0u32 >> shift) & 0xff) as f32;
                (ca + (cb - ca) * t) as u32
            };
            (ch(16) << 16) | (ch(8) << 8) | ch(0)
        } else {
            0xaebcd6
        };
        self.disc.set([x, y]);
        let cd = SKY_D * 1.9;
        self.corona
            .set([x + SKY_D / 2.0 - cd / 2.0, y + SKY_D / 2.0 - cd / 2.0]);
        for (crater, (fx, fy, fd)) in self.craters.iter().zip([
            (0.66f32, 0.70f32, 0.17f32),
            (0.76, 0.45, 0.12),
            (0.56, 0.80, 0.09),
        ]) {
            crater.set([x + (fx - fd / 2.0) * SKY_D, y + (fy - fd / 2.0) * SKY_D]);
        }
        self.fill.set(color(hex).alpha(fade));
        self.fade.set(fade);
        self.cycle = cycle;
        self.is_day = is_day;
    }
}

const SKY_CYCLE: f64 = 720.0;
const SETTINGS_POLL_INTERVAL: Duration = Duration::from_millis(500);
const SKY_D: f32 = 26.0;

thread_local! {
    /// UI 线程保存句柄;控件回调用它启动后台任务或关窗。
    static HANDLE: RefCell<Option<AppHandle<State>>> = const { RefCell::new(None) };
}

fn ui_handle() -> Option<AppHandle<State>> {
    HANDLE.with(|handle| handle.borrow().clone())
}

/// 打开设置窗并跑事件循环;窗口关掉才返回。
pub fn run() {
    let mut state = State {
        core: load_core(),
        ..State::default()
    };
    // 真实窗口先填系统偏好;测试/缺省状态仍回退到框架快照。
    state.appearance = Some(theme::Appearance::of_system());
    state.reduced_motion = Some(!theme::client_area_animation());
    state.initial_groups_pending = true;
    let spec = AppSpec {
        families: ("Noto Sans SC", "Noto Sans SC"),
        min_size: Some((760.0, 480.0)),
        // 弹层全靠 rune 原生机制:卡片是 `.modal(...)`(Esc 关、点外关、焦点圈住),
        // 选择器是 `listbox` 焦点组(方向键巡游、回车/空格确认),无需 on_key。
        on_key: None,
        poll: Some(settings_poll),
        ..AppSpec::new("掠影设置", (960.0, 680.0), State::default, view)
    };
    let app = App::new(spec).tab_visits_controls(true).init(move || state);
    let handle = app.handle();
    HANDLE.with(|slot| *slot.borrow_mut() = Some(handle.clone()));
    // 首帧后再跑引擎状态与重排模型,首屏不被管道请求阻塞;Option 保证只一次。
    let mut startup = Some(handle);
    let app = app.on_ready(move |_| {
        if let Some(handle) = startup.take() {
            start_startup_load(handle);
        }
    });
    app.run();
}

/// 启动时读配置与平台侧数据;配置问题写进页脚提示。
fn load_core() -> Core {
    let path = config::path();
    let cfg = path
        .as_ref()
        .map_or_else(AppConfig::default, |p| config::load(p));
    let mut settings = Settings::with_config(cfg);
    if let Some(issue) = settings.cfg.config_issues.first() {
        settings.say(
            Notice::Error,
            format!(
                "配置有 {} 处问题:{} ({})",
                settings.cfg.config_issues.len(),
                issue.message,
                issue.layer
            ),
        );
    }
    settings.path = path;
    // 引擎状态由首帧后的后台线程读取,首屏不为两条管道请求阻塞。
    settings.status_loading = true;
    settings.current = update::current_version();
    // 扩展目录扫描、OCR 目录检查、运行指标读取都放到首帧后的后台任务;
    // 首屏先用空列表,加载完再由 update 落回同一份状态。
    Core {
        settings,
        release: None,
    }
}

/// 窗顶装饰日月。12 分钟一整圈(720 秒):前半圈太阳、后半圈
/// 月亮,各走正弦弧从左升右落,接近地平线时渐隐。
fn sky_body(values: &Sky) -> Vec<El> {
    const D: f32 = SKY_D;
    let is_day = values.is_day;
    let mut bodies: Vec<El> = Vec::new();
    if is_day {
        // 太阳日冕由透明渐变绘制。
        let cd = D * 1.9;
        bodies.push(
            el().absolute(0.0, 0.0)
                .w(cd)
                .h(cd)
                .radius(cd / 2.0)
                .radial_gradient(
                    [0.5, 0.5],
                    cd / 2.0,
                    [
                        (0.0, color(0xff9a50).alpha(0.35)),
                        (0.55, color(0xff9a50).alpha(0.12)),
                        (1.0, color(0xff9a50).alpha(0.0)),
                    ],
                )
                .live_offset(&values.corona)
                .live_opacity(&values.fade)
                .key("sun-corona")
                .a11y_hidden(),
        );
    }
    let disc = el()
        .absolute(0.0, 0.0)
        .w(D)
        .h(D)
        .radius(D / 2.0)
        .live_offset(&values.disc)
        .live_fill(&values.fill)
        .key(if is_day { "sun" } else { "moon" })
        .a11y_hidden();
    bodies.push(disc);
    if !is_day {
        // 月坑三粒,比例照抄工具栏月亮:两个月亮是同一个月亮。
        // 坑在盘之上(后画),全部绝对坐标平铺,不套层。
        for (ci, fd) in [0.17f32, 0.12, 0.09].into_iter().enumerate() {
            let d = fd * D;
            bodies.push(
                el().absolute(0.0, 0.0)
                    .w(d)
                    .h(d)
                    .radius(d / 2.0)
                    .fill(color(0x4a5568).alpha(0.7))
                    .live_offset(&values.craters[ci])
                    .live_opacity(&values.fade)
                    .key(format!("crater{ci}"))
                    .a11y_hidden(),
            );
        }
    }
    bodies
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    // 系统关掉"动画效果"时,框架把弹簧动效降级为淡出;真实窗口用
    // poll 缓存的运行时值,默认/测试状态回退到宿主快照。
    let reduced = s
        .reduced_motion
        .unwrap_or_else(|| cx.system_reduced_motion());
    cx.reduced_motion(reduced);
    scene(s)
}

/// 前台按半秒期限复查系统外观、减少动态与日月相位;未到期限、窗口隐藏、
/// 减少动态或高对比时都不推进日月,隐藏时也不读注册表。外观/减动效真的
/// 变了才返回 true;日月只更新 Live 源,只有昼夜切换才提交一次重绘。
fn settings_poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    if !tx.window_visible() {
        s.next_poll_at = 0.0;
        return false;
    }
    if now < s.next_poll_at {
        return false;
    }
    s.next_poll_at = now + SETTINGS_POLL_INTERVAL.as_secs_f64();
    let appearance = theme::Appearance::of_system();
    let reduced = !theme::client_area_animation();
    let mut changed = false;
    if s.appearance != Some(appearance) {
        s.appearance = Some(appearance);
        changed = true;
    }
    if s.reduced_motion != Some(reduced) {
        s.reduced_motion = Some(reduced);
        changed = true;
    }
    if !reduced && !matches!(appearance, theme::Appearance::HighContrast) {
        let was_day = s.sky.is_day;
        s.sky.advance(now);
        changed |= s.sky.is_day != was_day;
    }
    tx.wake_after(SETTINGS_POLL_INTERVAL);
    changed
}

/// 0xRRGGBB 转线性 sRGB 颜色;转换共享一份,见 `lueying_server::theme::srgb`。
fn color(rgb: u32) -> Color {
    theme::srgb(rgb)
}

/// 页面需要的提示色与主题色选项,顺序同 `ACCENTS`。设置窗固定黑瓷:
/// 普通外观下列出与黑瓷配套的 dark 预设;系统高对比时用系统 accent。
fn page_colors(c: &Colors, appearance: theme::Appearance) -> PageColors {
    PageColors {
        notice_info: c.text_secondary,
        notice_success: c.success,
        notice_error: c.danger,
        accents: ACCENTS
            .iter()
            .map(|accent| match appearance {
                theme::Appearance::HighContrast => c.accent,
                _ => accent.dark[0],
            })
            .collect(),
    }
}

fn scene(s: &State) -> El {
    // 外观由 poll 缓存;高对比度让位系统色,普通深浅仍固定中性黑瓷。
    let appearance = s.appearance.unwrap_or_else(theme::Appearance::of_system);
    // 固定中性黑瓷:瓷是身份材质,不跟系统深浅或候选窗材质走;
    // 高对比度让位系统色。
    let colors = if matches!(appearance, theme::Appearance::HighContrast) {
        theme::colors_with(appearance, 0)
    } else {
        theme::ceramic_colors()
    };
    let kit = Kit::from_palette(PaletteSeed {
        bg: color(colors.bg),
        fg: color(colors.text),
        accent: color(colors.accent),
    });
    let page_colors = page_colors(&colors, appearance);
    let page = s.core.settings.page(&page_colors);
    let notice_color = if page.notice_tint == page_colors.notice_error {
        colors.danger
    } else if page.notice_tint == page_colors.notice_success {
        colors.success
    } else {
        colors.text_secondary
    };

    let header = row()
        .key("header")
        .w_full()
        .h(58.0)
        .px(18.0)
        .gap(16.0)
        .center_y()
        .child(
            col()
                .key("titles")
                .grow(1.0)
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text(page.title.clone())
                        .font(TextStyle::new(21.0, 600.0).lh(25.0))
                        .color(color(colors.text))
                        .truncate(),
                )
                .child(
                    text(page.subtitle.clone())
                        .font(TextStyle::new(11.0, 400.0))
                        .color(color(colors.text_secondary))
                        .truncate(),
                ),
        )
        .child(
            TextInput::new(&s.search)
                .placeholder("搜索设置")
                .label("搜索设置")
                .width(Some(240.0))
                .on_edit(|s: &mut State| &mut s.search)
                .on_change(|s: &mut State, _| {
                    let query = s.search.text.clone();
                    s.core.settings.set_search(query);
                })
                .build(&kit)
                .key("search"),
        )
        .child(
            page.header_button
                .as_ref()
                .map_or_else(el, |button| button_el(button, &kit)),
        );

    // 侧栏导航是一个 list 焦点组:Tab 只停一次,方向键在条目间巡游,
    // 回车/空格激活,选中项即 a11y 的 selected。
    let n_nav = page.nav.len();
    let mut nav = col()
        .key("nav")
        .role("list")
        .label("设置分类")
        .focus_group()
        .w(148.0)
        .gap(3.0)
        .px(10.0)
        .py(14.0);
    for (i, item) in page.nav.iter().enumerate() {
        let selected = i == page.active_nav;
        let base = item.id.base.clone();
        nav = nav.child(
            row()
                .key(format!("nav-{}", base))
                .role("listitem")
                .label(item.text.clone())
                .position_in_set(i + 1, n_nav)
                .focusable(true)
                .focus_selected(selected)
                .focus_ring(2.0, -2.0, color(colors.accent_text))
                .w_full()
                .h(34.0)
                .px(12.0)
                .radius(8.0)
                .center_y()
                .fill(if selected {
                    color(colors.selected_bg)
                } else {
                    Color::TRANSPARENT
                })
                .hover(color(colors.hover))
                .on_press_tx(move |s: &mut State, _| activate(s, base.clone(), 0))
                .child(
                    text(item.text.clone())
                        .font(TextStyle::new(13.0, if selected { 500.0 } else { 400.0 }))
                        .color(color(if selected {
                            colors.selected_text
                        } else {
                            colors.text
                        })),
                ),
        );
    }

    let body = row()
        .key("body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(nav)
        .child(page_scene(&page, &kit, &colors, appearance));

    let mut footer = row()
        .key("footer")
        .w_full()
        .min_h(48.0)
        .px(18.0)
        .gap(10.0)
        .center_y()
        .child(
            text(page.notice.clone())
                .key("message")
                .font(TextStyle::new(12.0, 400.0))
                .color(color(notice_color))
                .grow(1.0)
                .truncate(),
        );
    for button in &page.footer_buttons {
        footer = footer.child(footer_button_el(button, &kit));
    }

    let mut base = col()
        .key("window")
        .role("window")
        .w_full()
        .h_full()
        .fill(color(colors.bg));
    // 窗宽变化只更新 Live 位置,不重建整页;live_only 让 resize 走 Rune 的
    // 只重排不重跑 view 路径。
    base = base.on_layout_tx(|s: &mut State, [_, _, width, _], tx| {
        s.sky.set_width(width);
        tx.live_only();
    });
    base = base.child(header).child(body).child(footer);
    // 天体放在搜索框之后绘制,以免被搜索框挡住。
    if !matches!(appearance, theme::Appearance::HighContrast) {
        for body in sky_body(&s.sky) {
            base = base.child(body);
        }
    }

    let mut layers = Vec::new();
    overlay_scene(
        s,
        &s.overlay,
        &kit,
        &colors,
        &page_colors,
        appearance,
        &mut layers,
    );
    root(base, layers)
}

/// 右栏:滚动的卡片流。
fn page_scene(page: &model::Page, kit: &Kit, colors: &Colors, appearance: theme::Appearance) -> El {
    let mut cards = col().key("cards").w_full().gap(12.0);
    // 相邻同名分组只画一次标题,官方扩展的多张卡片不重复起头。
    let mut previous_title = None;
    for group in &page.groups {
        let show_title = previous_title != Some(group.title.as_str());
        cards = cards.child(group_card(group, kit, colors, appearance, show_title));
        previous_title = Some(group.title.as_str());
    }
    col()
        .key("page")
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .px(14.0)
        .pb(14.0)
        // 滚动边缘渐隐,官方 settings 示例的内容列同款:提示还有没滚到的卡片。
        .clip_fade(0.0, 8.0, 0.0, 16.0)
        .scroll_margin(18.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(cards)
}

fn group_card(
    group: &model::Group,
    kit: &Kit,
    colors: &Colors,
    appearance: theme::Appearance,
    show_title: bool,
) -> El {
    let extension = match group.rows.as_slice() {
        [
            model::Row {
                control: Control::Buttons { items },
                ..
            },
        ] => items.first().filter(|button| {
            matches!(
                button.id.base.as_str(),
                crate::settings::view::ids::EXT_STORE | crate::settings::view::ids::EXT_INSTALLED
            )
        }),
        _ => None,
    };
    let key = extension.map_or_else(
        || group.title.clone(),
        |button| format!("{}-{}", button.id.base, button.id.index),
    );
    // 卡片铺在不透黑瓷窗底上:层级由表面色与结构描边承担,不再从
    // 窗底色伪造一层环境釉光;真实光只来自界面发光体本身。
    let mut card = col()
        .key(format!("group-{key}"))
        .w_full()
        .radius(12.0)
        .fill(color(colors.surface))
        .border(1.0, color(colors.border));
    if let Some(button) = extension {
        let id = button.id.clone();
        card = card
            .cursor(Cursor::Pointer)
            .on_press(move |s: &mut State| activate(s, id.base.clone(), id.index));
    }
    let mut inner = col().w_full().padding(10.0);
    for (i, row_data) in group.rows.iter().enumerate() {
        inner = inner.child(setting_row(row_data, kit, colors, appearance).key(format!("row-{i}")));
        if i + 1 < group.rows.len() {
            inner = inner.child(
                el().h(1.0)
                    .ml(10.0)
                    .fill(color(colors.border))
                    .a11y_hidden(),
            );
        }
    }
    card = card.child(inner);
    let mut section = col().key(format!("section-{key}")).w_full().gap(6.0);
    if show_title {
        section = section.child(
            text(group.title.clone())
                .font(TextStyle::new(12.0, 600.0))
                .color(color(colors.text_secondary))
                .ml(4.0),
        );
    }
    section.child(card)
}

fn setting_row(
    row_data: &model::Row,
    kit: &Kit,
    colors: &Colors,
    appearance: theme::Appearance,
) -> El {
    let info = || {
        col()
            .key("info")
            .grow(1.0)
            .min_w(0.0)
            .gap(2.0)
            .child(
                text(row_data.label.clone())
                    .font(TextStyle::new(13.0, 400.0).lh(18.0))
                    .color(color(colors.text))
                    .truncate(),
            )
            .child(
                text(row_data.detail.clone())
                    .font(TextStyle::new(11.0, 400.0).lh(15.0))
                    .color(color(colors.text_secondary))
                    .wrap(),
            )
    };
    match &row_data.control {
        Control::Preview { style, .. } => col()
            .key("preview-row")
            .w_full()
            .gap(8.0)
            .px(10.0)
            .py(8.0)
            .child(info())
            .child(candidate_preview(style, colors, appearance)),
        _ => row()
            .key("setting-row")
            .w_full()
            .min_h(52.0)
            .px(10.0)
            .py(5.0)
            .gap(12.0)
            .center_y()
            .child(info())
            .child(control_el(
                &row_data.control,
                kit,
                colors,
                &row_data.label,
                appearance,
            )),
    }
}

/// 候选窗预览:用真实 panel 布局量出固定条/竖排的每条矩形与圆角;
/// 预览按 0.9 缩放画,最小设置宽度也留得下横排,竖排预算更窄。
/// 不画可点的条尾箭头——结构性预览不是交互件,模型已留了同样的尾宽。
fn candidate_preview(
    style: &model::CandidatePreview,
    colors: &Colors,
    appearance: theme::Appearance,
) -> El {
    let metrics = Metrics::scaled(style.font_scale * 0.9);
    let scale = metrics.scale();
    let max_text_width = 380.0 * scale;
    let spec = PanelSpec {
        width: 0.0,
        max_text_width,
        expand: false,
        items: style
            .candidates
            .iter()
            .take(style.page_size.clamp(1, 9))
            .enumerate()
            .map(|(i, candidate)| Item {
                text: panel::ellipsize(candidate, max_text_width, metrics.text, &Estimate),
                hint: String::new(),
                selected: i == 0,
            })
            .collect(),
        grid: Vec::new(),
        scroll: None,
        layout: if style.vertical {
            Layout::Column
        } else {
            Layout::Wrap
        },
    };
    let (w, h) = (
        panel::panel_width(&spec, &metrics, &Estimate),
        panel::panel_height(&spec, &metrics, &Estimate),
    );
    let radius = panel::surface_radius(spec.is_strip(), w, h, scale);
    let high_contrast = matches!(appearance, theme::Appearance::HighContrast);
    let (selected_fill, selected_ink) = if high_contrast {
        (color(colors.selected_bg), color(colors.selected_text))
    } else {
        theme::capsule_colors(style.accent)
    };
    let mut surface = el()
        .key("candidate-preview")
        .w(w)
        .h(h)
        .radius(radius)
        .continuous_corners()
        .clip_rounded(radius)
        .fill(color(colors.surface))
        .border(1.0, color(colors.border));
    for (i, (item, rect)) in spec
        .items
        .iter()
        .zip(panel::item_rects(&spec, &metrics, &Estimate))
        .enumerate()
    {
        let mut cell = if item.selected {
            lueying_server::capsule::selection_capsule(rect, scale, selected_fill, high_contrast)
                .key(format!("candidate-{i}"))
        } else {
            el().absolute(rect.left, rect.top)
                .w(rect.width())
                .h(rect.height())
                .key(format!("candidate-{i}"))
        };
        cell = cell
            .child(
                text(format!("{}", i + 1))
                    .absolute(
                        panel::ITEM_PAD * scale,
                        panel::ink_y(rect.height(), metrics.small),
                    )
                    .font(TextStyle::new(metrics.small, 400.0))
                    .color(if item.selected {
                        selected_ink
                    } else {
                        color(colors.text_tertiary)
                    }),
            )
            .child(
                text(item.text.clone())
                    .absolute(
                        panel::TEXT_X * scale,
                        panel::ink_y(rect.height(), metrics.text),
                    )
                    .w((rect.width() - (panel::TEXT_X + panel::ITEM_PAD) * scale).max(1.0))
                    .font(TextStyle::new(metrics.text, 400.0))
                    .color(if item.selected {
                        selected_ink
                    } else {
                        color(colors.text)
                    })
                    .truncate(),
            );
        surface = surface.child(cell);
    }
    surface
}

fn control_el(
    control: &Control,
    kit: &Kit,
    colors: &Colors,
    label: &str,
    appearance: theme::Appearance,
) -> El {
    match control {
        Control::Toggle { id, on } => {
            let base = id.base.clone();
            Switch::new(*on)
                .label(label)
                .hide_label()
                .on_toggle(move |s: &mut State| activate(s, base.clone(), 0))
                .build(kit)
        }
        Control::Segment {
            id,
            options,
            selected,
            cell_width,
        } => {
            let labels: Vec<String> = options.iter().map(|option| option.text.clone()).collect();
            let base = id.base.clone();
            let group = SegmentedControl::new(&labels, Some(*selected)).label(label);
            let group = match cell_width {
                Some(width) => group.width(Some(*width * labels.len() as f32)),
                None => group.fit(),
            };
            group
                .on_pick(move |s: &mut State, index, tx| {
                    // 主题色这类分段切换会让整页换色;官方主题变化用 CALM 弹簧渐变。
                    tx.color_motion(motion::CALM);
                    activate(s, base.clone(), index)
                })
                .build(kit)
        }
        Control::Slider { id, value } => {
            let base = id.base.clone();
            Slider::new(format!("slider-{}", id.base), *value)
                .range(0.0..=1.0)
                .step(0.05)
                .label(label)
                .hide_label()
                .width(180.0)
                .value_text(format!("{:.0}%", value * 100.0))
                .on_change(move |s: &mut State, v, _done| {
                    s.core.settings.set_slider(&base, v);
                })
                .build(kit)
        }
        Control::Buttons { items } => buttons_el(items, kit),
        Control::ButtonsToggle {
            items,
            toggle,
            toggle_on,
        } => {
            let base = toggle.base.clone();
            row()
                .key("buttons-toggle")
                .gap(8.0)
                .center_y()
                .child(buttons_el(items, kit))
                .child(
                    Switch::new(*toggle_on)
                        .label(label)
                        .hide_label()
                        .on_toggle(move |s: &mut State| activate(s, base.clone(), 0))
                        .build(kit),
                )
        }
        Control::Preview { style, .. } => candidate_preview(style, colors, appearance),
        Control::None => el(),
    }
}

/// 滑杆:轨道 + 左侧强调色高亮段 + 圆形拇指;拖动即改值。
/// 取值 0..=1,保存按钮把整份配置落盘。写法对齐官方 settings 示例的滑杆:
/// a11y 走 role/range_value/on_step(方向键 0.05 步进),按下记值、Esc 取消恢复,
/// 点在轨道远处用弹簧滑过去,拖动中 tx.instant() 让拇指严格跟手。
fn buttons_el(items: &[model::Button], kit: &Kit) -> El {
    let mut buttons = row().key("buttons").gap(6.0).center_y();
    for button in items {
        buttons = buttons.child(button_el(button, kit));
    }
    buttons
}

fn button_el(button: &model::Button, kit: &Kit) -> El {
    let variant = match button.kind {
        ButtonKind::Primary => ButtonVariant::Contrast,
        ButtonKind::Secondary | ButtonKind::Ghost => ButtonVariant::Outline,
    };
    let base = button.id.base.clone();
    let index = button.id.index;
    KitButton::new(button.text.clone())
        .variant(variant)
        .control_size(ControlSize::Small)
        .disabled(!button.enabled)
        .on_press(move |s: &mut State| activate(s, base.clone(), index))
        .build(kit)
}

/// 页脚按钮:回车只在它自己聚焦时激活,不设全局默认按钮。
fn footer_button_el(button: &model::Button, kit: &Kit) -> El {
    let base = button.id.base.clone();
    let control = button_el(button, kit).key(format!("footer-{base}"));
    if !button.enabled {
        return control;
    }
    // Native focused-button Return: ignores key repeats and modified Return,
    // and still lets the KitButton's own on_press do the activation.
    control.press_on_return()
}

mod dialogs;
mod handlers;

pub use dialogs::selftest;
use dialogs::*;
#[cfg(debug_assertions)]
pub use dialogs::{snap_candidate, snap_page};
use handlers::*;
