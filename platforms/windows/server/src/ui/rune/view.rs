//! 候选窗控件树:条/棋盘、控制轨、菜单与量字。

use super::placement::candidate_radius;
use super::*;

/// 每帧重建候选窗的控件树;几何全部来自 panel.rs,所指即所画。
pub(super) fn view(s: &Candidate, cx: &mut rune::Cx<Candidate>) -> El {
    // 减少动态效果用 poll 的运行时读取(s.fx.reduce);host 的建窗
    // 快照可能落后于刚改的系统设置。用户关闭特效同样走即时档,
    // 不把空间移动强加给关动效的人。
    cx.reduced_motion(s.fx.reduce || !s.effects());
    if s.fx.last.is_none() {
        return el();
    }
    let Some(geom) = &s.geom else {
        return el();
    };
    let appearance = s.appearance;
    let high_contrast = matches!(appearance, lueying_server::theme::Appearance::HighContrast);
    // 选中胶囊的实色与字色不依赖捕获,首帧就固定;真实玻璃面依赖当前这帧
    // 已采到的背板,采不到时走实底,不在空底上画半透明假玻璃。
    let glass = !s.private
        && s.material.is_glass()
        && s.glass_wanted(high_contrast)
        && s.backdrop.is_some();
    let (_, _, accent) = place::ui_options(&s.state);
    let palette = palette_of(s, accent, high_contrast);
    let scale = geom.metrics.scale();
    let dpi = s.scale;
    let radius = candidate_radius(s.fx.placement.panel, geom) / dpi;
    let mut root = el().w_full().h_full();
    // 面板矩形是窗口内的一块:条贴光标侧,展开时铺满。矩形变化交给
    // 布局弹簧,展开/收起的形变由 Rune 原生推进。
    let bx = (s.fx.placement.panel.0 - s.fx.placement.window.0) as f32 / dpi;
    let by = (s.fx.placement.panel.1 - s.fx.placement.window.1) as f32 / dpi;
    if glass && let Some(backdrop) = &s.backdrop {
        // 活背板只铺面板矩形:它只给玻璃的 backdrop_blur 当底图。
        // 面板外的空带不画任何东西,alpha=0 直接透出真桌面——铺整张
        // 捕获图反而会把错位的残影留在候选页即将展开的位置。
        // transition/motion 与 body 同款:展开/收起与入场时跟面板走同一条
        // 轨迹,否则方角补丁会在圆角面板外闪一下。
        // 背板贴屏不贴形:截图按最终面板矩形一次抓成,展开/收起时
        // 元素矩形仍跟 body 同一条弹簧,但像素 1:1 不缩放(真玻璃是
        // 光圈在屏上滑,折射图样不跟着拉伸)。锚边取贴光标的一侧:
        // 向上展开钉底、向下展开钉顶,收起时正好停在固定条的位置。
        // 元素外扩捕获 margin:棱缘折射要在形状外沿几像素内采到真桌面,
        // 铺到棱缘采样半径为止;裁圆半径同步外扩。像素 1:1 锚贴光标侧,
        // 展开/收起与活桌面重捕都保持屏幕对齐。
        let pl = capture_pad(dpi) as f32 / dpi;
        root = root.child(crate::ui::material::rounded_surface(
            el().absolute(bx - pl, by - pl)
                .w(s.fx.placement.panel.2 as f32 / dpi + 2.0 * pl)
                .h(s.fx.placement.panel.3 as f32 / dpi + 2.0 * pl)
                .transition(Transition::offset(0.0, 6.0).combined(Transition::opacity()))
                .motion(motion::SETTLE)
                // 方形图像补丁垫在圆角面板下,角上会戳出来——同半径裁圆。
                .pixels_fit(backdrop, SurfaceFit::Fill)
                .surface_unscaled(true)
                .surface_anchor(
                    Align::Start,
                    if s.fx.above == Some(true) {
                        Align::End
                    } else {
                        Align::Start
                    },
                ),
            radius + pl,
        ));
    }
    let mut body = crate::ui::material::rounded_surface(
        col()
            .absolute(bx, by)
            .w(s.fx.placement.panel.2 as f32 / dpi)
            .h(s.fx.placement.panel.3 as f32 / dpi)
            // key 锚定 key 路径:sel/格子的 keyed 祖先两侧一致,条↔棋盘
            // 是同一节点——sel 才能持久化做矩形渐变拉伸。
            .key("body")
            .hit()
            // 入场:从光标侧滑入并淡入;挂载过渡只在 animated 提交里播,
            // fresh 路径显式打 tx.animated()。顺带盖住复显首帧的透明空窗。
            .transition(Transition::offset(0.0, 6.0).combined(Transition::opacity()))
            .motion(motion::SETTLE)
            .on_wheel(|s: &mut Candidate, e, _| s.on_wheel_points(e.dy))
            .on_secondary_press_local(|s: &mut Candidate, p, _| s.on_secondary(p.x, p.y)),
        radius,
    );
    // 玻璃的光学面:独立 effect slot 兄弟元素,盖在捕获层之上、内容
    // 之下。折射、色散、frost 与 rim 全在 rune-fx lens 的 GPU 着色器;
    // 滑杆 frost 经 effect_data 连续进 shader;slot 矩形与圆角跟随
    // 面板弹簧(同款 transition/motion),形状同步零手写代码。
    if glass && matches!(s.material, UiMaterial::Glass) {
        root = root.child(
            rune::effect(crate::ui::lens::LENS)
                .absolute(bx, by)
                .w(s.fx.placement.panel.2 as f32 / dpi)
                .h(s.fx.placement.panel.3 as f32 / dpi)
                .radius(radius)
                .transition(Transition::offset(0.0, 6.0).combined(Transition::opacity()))
                .motion(motion::SETTLE)
                .effect_backdrop(true)
                .effect_bleed(28.0)
                .effect_data([s.frost, s.glass_env, 0.0, 0.0]),
        );
    }
    match (s.material, glass) {
        // 玻璃激活:面板表面就是 lens 的输出,body 本身不画任何底——
        // 画实底会把 lens 盖住。内容(文字/选中胶囊)照常画在最上层。
        (UiMaterial::Glass, true) => {}
        // 黑瓷:不透的共享石墨胎体,同构釉面。釉面的光全部来自环境
        // 采样:面板上方亮则光泽与上缘亮,环境暗则哑光,没有凭空的光。
        (UiMaterial::Ceramic, _) if !high_contrast => {
            body = crate::ui::material::ceramic_face(body, &palette, scale)
                // 瓷面受光 primitive:rune-light 的 bevel/gloss 参数在
                // compositor 侧,这里只声明身份。
                .mark(lueying_server::lighting::MARK_SHELL);
        }
        // 背板/动效不可用:实底主题兜底,绝不露原始桌面。
        _ => {
            body = body
                .fill(rgb(palette.bg))
                .border(1.0 * scale, rgb(palette.border));
        }
    }
    let (selected_fill, selected_ink) = if high_contrast {
        (rgb(palette.selected_bg), rgb(palette.selected_text))
    } else {
        lueying_server::theme::capsule_colors(palette.accent)
    };
    let look = Look {
        palette: &palette,
        selected_fill,
        selected_ink,
        high_contrast,
    };
    body = body.child(content(s, geom, &look));
    root = root.child(body);
    if let Menu::Open { gidx, text, .. } = &s.fx.menu
        && s.fx
            .last
            .as_ref()
            .is_some_and(|last| last.view.candidates.get(*gidx) == Some(text))
        && menu_rect(*gidx, s, geom).is_some()
    {
        root = root.child(menu_card(s, geom, &look, *gidx, text));
    }
    root
}

/// 面板内容:固定条或展开棋盘,加右侧控制轨与条尾箭头。
fn content(s: &Candidate, geom: &Geom, look: &Look) -> El {
    let meas: &dyn Measure = s;
    // 条与棋盘共用同一层视口:格子与字的父路径两侧一致,key 才能跨翻转
    // 持久——移除/新增的子节点靠同一 key 原地落位,而不是重挂载(父路径
    // 一变就走重挂载;当年 sel 同理)。形态切换的提交里视口走
    // instant_changes,字不再跨条↔棋盘飞行。
    let expanded = geom.spec.expand && matches!(geom.spec.layout, Layout::Wrap);
    let scale = geom.metrics.scale();
    // 视口与控制层都是 absolute(0,0) 覆盖:el() 的子节点纵向排流,
    // 流内的第二个全尺寸子节点会被推到面板外——控制轨(箭头/滚动条)
    // 消失就是这个原因;全部改覆盖层,不留流内兄弟。
    let mut viewport = el().absolute(0.0, 0.0).w_full().h_full();
    if expanded {
        // 棋盘:上下边缘线性渐隐(clip_fade_linear 的文档场景:
        // "a transcript fading into the top of a composer"),提示还有内容没滚到。
        viewport = viewport.clip_fade_linear(0.0, 16.0 * scale, 0.0, 16.0 * scale);
    }
    // 翻页推入挂在视口上:只在翻页滑动时播;挂在条自己的包装层会断开
    // 格子两侧的父路径。fresh 的 animated 提交里挂载不重演,否则会与
    // 面板入场过渡叠着闪。key 钉住视口身份:选中胶囊在它前面来去,
    // 没 key 时它的父内 index 跟着挪=每帧重挂载,武装过的推入被反复
    // 回放,元素看着从右缘一次次飞入。
    viewport = viewport.key("viewport");
    viewport = viewport.transition(s.fx.slide_edge.map_or(Transition::none(), |edge| {
        // 推入叠加官方 blur_replace(整块模糊替换 + 轻缩放),翻页更软。
        Transition::push(edge).combined(Transition::blur_replace())
    }));
    if s.fx.form_changed {
        viewport = viewport.instant_changes();
    }
    // 条、竖排与棋盘共用同一个原生 flex-wrap 流:格子始终是 flow 的直接
    // 子节点,父路径不随形态变化;宽度/间距仍取 panel 的同一份矩形。
    let (first, cells) = if expanded {
        let cells = panel::grid_cells(&geom.spec, &geom.metrics, meas);
        (cells.first().copied(), cells)
    } else {
        let rects = panel::item_rects(&geom.spec, &geom.metrics, meas);
        (rects.first().copied(), rects)
    };
    let mut flow = row()
        .key("flow")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .flex_wrap()
        .px(first.map_or(0.0, |r| r.left))
        .py(first.map_or(0.0, |r| r.top))
        .gap(panel::GAP * scale);
    if expanded {
        for (candidate, rect) in geom.spec.grid.iter().zip(&cells) {
            flow = flow.child(cell_el(
                s,
                geom,
                look,
                &candidate.text,
                *rect,
                candidate.selected,
                candidate.index,
            ));
        }
    } else {
        let page_start = s.page_start();
        for (index, (item, rect)) in geom.spec.items.iter().zip(&cells).enumerate() {
            flow = flow.child(item_el(
                s,
                geom,
                look,
                item,
                &Cell {
                    rect: *rect,
                    index,
                    gidx: page_start + index,
                    hovered: s.fx.hover == Some(index),
                },
            ));
        }
    }
    viewport = viewport.child(flow);
    // 选中胶囊垫在格子下,两侧都挂 layer(父路径一致才持久);先于视口画。
    // 中心保持实心主题色,光只沿轮廓与外溢光走;高对比直接用系统
    // 选中实底/字色,不加装饰光。
    let mut layer = el().w_full().h_full();
    if let Some(rect) = s.fx.sel_rect {
        // 目标矩形直接喂给 keyed 胶囊,矩形渐变拉伸由 Rune 原生
        // motion 推进。key 带页/形态身份:跨页、条↔棋盘、布局切换
        // 是旧节点退出 + 新节点进入(淡入淡出),只有同形态内的槽间
        // 迁移做矩形飞行——正是手写弹簧时代的 reset/retarget 语义。
        let capsule = lueying_server::capsule::selection_capsule(
            rect,
            scale,
            look.selected_fill,
            look.high_contrast,
        );
        // 黑瓷里胶囊是唯一光源:标记 emitter,灯位每帧取自它的矩形,
        // 弹簧飞行时光跟着飞。玻璃模式不标——lens 光学的边缘光自足。
        let capsule = if matches!(s.material, UiMaterial::Ceramic) && !look.high_contrast {
            capsule.mark(lueying_server::lighting::MARK_EMITTER)
        } else {
            capsule
        };
        layer = layer.child(
            capsule
                .key(format!(
                    "sel-{}-{}-{:?}",
                    s.fx.last.as_ref().map(|l| l.view.page).unwrap_or(0),
                    s.fx.last.as_ref().map(|l| l.view.expanded).unwrap_or(false),
                    geom.spec.layout,
                ))
                .motion(motion::SETTLE),
        );
    }
    layer = layer.child(viewport);
    layer = layer.child(control_tree(s, geom, look));
    layer
}

/// 一个候选格的布局事实:矩形、页内序号、全列表序号与悬停态。
#[derive(Clone, Copy)]
struct Cell {
    rect: Rect,
    index: usize,
    gidx: usize,
    hovered: bool,
}

/// 固定条的一条候选:序号、文字与注音;选中垫实心主题色胶囊。
fn item_el(s: &Candidate, geom: &Geom, look: &Look, item: &Item, at: &Cell) -> El {
    let Cell {
        rect,
        index,
        gidx,
        hovered,
    } = *at;
    let scale = geom.metrics.scale();
    let mut cell = col()
        .w(rect.width())
        .h(rect.height())
        .radius(rect.height() * 0.5)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(item.text.clone())
        // key 持久身份:无 key 的格子 id 会被回收,撞上退出中节点的
        // id 就继承它在途的动画位置(日志实测 486)——整个格子带字从
        // 右边滑回来。同 key 让条↔棋盘是同一节点:形态切换提交里节点
        // 原地落位,不重挂载也不飞。不配 motion:格子矩形瞬间到位。
        .key(format!("cell-{}-{gidx}-{}", s.comp, item.text))
        .press_on_down()
        .on_press(move |s: &mut Candidate| s.pick_slot(index));
    // 格子本身透明不可见,不需要动效;身份由 key 保持,形态切换时原地落位。
    // 悬停高亮:原生路径交给 El::hover 悬停叠加(零视图提交);
    // 回落注入路径没有元素悬停,仍读 fx.hover 画 fill。
    if !item.selected {
        cell = if hovered {
            cell.fill(look.tint(look.palette.hover, 0x66))
        } else {
            cell.hover(look.tint(look.palette.hover, 0x66))
        };
    }
    // 选中语义在按键当帧就成立:索引与正文用实心胶囊上的高对比字色,
    // 不跟随胶囊位置换色。未选中序号保持原弱字样式。
    let index_ink = if item.selected {
        look.selected_ink
    } else if look.high_contrast {
        rgb(look.palette.text)
    } else {
        rgb(look.palette.text_tertiary)
    };
    cell = cell
        .child(
            text(format!("{}", index + 1))
                .absolute(
                    panel::ITEM_PAD * scale,
                    ink_y(rect.height(), geom.metrics.small),
                )
                .w(20.0 * scale)
                .font(TextStyle::new(geom.metrics.small, 400.0))
                .color(index_ink)
                .a11y_hidden(),
        )
        .child(
            // 字的持久节点:条与棋盘两侧同一个 key,翻转时节点不重挂,
            // 形态切换提交里原地落位。这里仍用 key 而不是 El::matched:
            // 条↔棋盘是同一节点原地改矩形,不需要配对飞行;上游 #2314
            // 修的是 matched 自身 offset/在途重匹配,不改变这个选择。
            text(ellipsized(s, geom, &item.text))
                .absolute(
                    panel::TEXT_X * scale,
                    ink_y(rect.height(), geom.metrics.text),
                )
                .key(format!("word-{}-{gidx}-{}", s.comp, item.text))
                .font(TextStyle::new(geom.metrics.text, 400.0))
                .color(if item.selected {
                    look.selected_ink
                } else {
                    rgb(look.palette.text)
                })
                .a11y_hidden(),
        );
    if !geom.spec.is_strip() && !item.hint.is_empty() {
        let shown = ellipsized(s, geom, &item.text);
        let hint_x = panel::TEXT_X * scale + s.text_width(&shown, geom.metrics.text) + 4.0 * scale;
        cell = cell.child(
            text(item.hint.clone())
                .absolute(hint_x, ink_y(rect.height(), geom.metrics.small))
                .w(100.0 * scale)
                .font(TextStyle::new(geom.metrics.small, 400.0))
                .color(if item.selected {
                    look.selected_ink
                } else if look.high_contrast {
                    rgb(look.palette.text)
                } else {
                    rgb(look.palette.text_tertiary)
                }),
        );
    }
    cell
}

/// 候选文字按可宽截断;固定条截到条尾,展开与竖排用 max_text_width 兜底。
fn ellipsized(s: &Candidate, geom: &Geom, text: &str) -> String {
    let scale = geom.metrics.scale();
    let budget = if geom.spec.is_strip() {
        (geom.width - panel::PAD_X * scale - panel::TEXT_X * scale - panel::ITEM_PAD * scale)
            .max(1.0)
    } else {
        geom.spec.max_text_width.max(1.0)
    };
    panel::ellipsize(text, budget, geom.metrics.text, s)
}

/// 右侧控制轨:竖槽 + 滚动条 + 条尾箭头;拖动与悬停都挂在这条轨上。
fn control_tree(s: &Candidate, geom: &Geom, look: &Look) -> El {
    let meas: &dyn Measure = s;
    let scale = geom.metrics.scale();
    // absolute 覆盖层:流内的全尺寸层会被前面的视口挤到面板外。
    let mut layer = el().absolute(0.0, 0.0).w_full().h_full().key("controls");
    if s.fx.form_changed {
        layer = layer.instant_changes();
    }
    let rail = panel::rail_rect(&geom.spec, &geom.metrics, meas, geom.height);
    let cap = panel::chevron_rect(&geom.spec, &geom.metrics, meas);
    if let Some(scroll) = geom.spec.scroll
        // 视觉宽度用悬停态几何;命中仍由 panel 的 16px 隐形区负责。
        && let Some((track, thumb)) = panel::scrollbar_rects(
            scroll,
            geom.width,
            geom.height,
            &geom.metrics,
            true,
        )
    {
        let (track_core, thumb_core) =
            panel::scrollbar_rects(scroll, geom.width, geom.height, &geom.metrics, false)
                .unwrap_or((track, thumb));
        // 悬停加宽不重跑 view:外层保持 7px 的透明命中框,原生 hover
        // 只点亮外圈;内层 3px 是静止态的实心条。chev 的
        // hover_passes_below 把 hover 透到这一层,press 仍归 chev。
        layer = layer
            .child(
                el().absolute(track.left, track.top)
                    .w(track.width())
                    .h(track.height())
                    .radius(track.width() * 0.5)
                    .hit()
                    .hover(if look.high_contrast {
                        rgb(look.palette.bg)
                    } else {
                        look.tint(look.palette.text_tertiary, 0x22)
                    })
                    .a11y_hidden()
                    .child(
                        el().absolute((track.width() - track_core.width()) * 0.5, 0.0)
                            .w(track_core.width())
                            .h_full()
                            .radius(track_core.width() * 0.5)
                            .fill(if look.high_contrast {
                                rgb(look.palette.bg)
                            } else {
                                look.tint(look.palette.text_tertiary, 0x40)
                            })
                            .a11y_hidden(),
                    ),
            )
            .child({
                // 键控滑块:位置交元素布局动画。行进时后缘欠阻尼,撞端
                // 过冲就是压缩、回弹复原;帧由 rt.animating 保,不押在
                // 会被宿主滤掉的定时器唤醒上。拖动与减动态即时跟手。
                let mut thumb_el = el()
                    .key("grid-thumb")
                    .absolute(thumb.left, thumb.top)
                    .w(thumb.width())
                    .h(thumb.height())
                    .radius(thumb.width() * 0.5)
                    .hit()
                    .hover(if look.high_contrast {
                        rgb(look.palette.text)
                    } else {
                        look.tint(look.palette.text_tertiary, 0x33)
                    })
                    .a11y_hidden()
                    .child(
                        el().absolute((thumb.width() - thumb_core.width()) * 0.5, 0.0)
                            .w(thumb_core.width())
                            .h_full()
                            .radius(thumb_core.width() * 0.5)
                            .fill(if look.high_contrast {
                                rgb(look.palette.text)
                            } else {
                                look.tint(look.palette.text_tertiary, 0xbb)
                            })
                            .a11y_hidden(),
                    )
                    .motion(THUMB_LEAD)
                    .lead(THUMB_LEAD, THUMB_TRAIL);
                if s.fx.reduce || s.fx.scroll_drag.is_some() {
                    thumb_el = thumb_el.instant_changes();
                }
                thumb_el
            });
    }
    if let Some(cap) = cap {
        let expanded = geom.spec.expand && matches!(geom.spec.layout, Layout::Wrap);
        // 箭头和 rail 是同一元素:展开+可滚时它的矩形就是整条 rail;
        // 形态切换提交里控制层同帧落位,弹簧不参与,非切换几何变化才拉伸。
        let track = rail.unwrap_or(cap);
        let is_rail = expanded && rail.is_some();
        let mut chev = el()
            .absolute(track.left, track.top)
            .w(track.width())
            .h(track.height())
            .cursor(Cursor::Pointer)
            .role("button")
            .label_static(if expanded {
                "收起候选窗"
            } else {
                "展开候选窗"
            })
            // 同一 key 持久节点:rect 从按钮形变到 rail 走 motion;
            // 无 transition 不淡入淡出。慢弹簧只作用于非切换的几何变化:
            // 前半段被生长的 body 裁剪边盖住,后半段在面板定型后可见地
            // 拉伸;切换提交里控制层同帧落位,按钮不会延迟长成轨道。
            .key("chev")
            .motion(Spring::new(0.5, 0.35))
            .transition(Transition::none())
            // 命中顶帽=收起/展开,命中轨道=拖滚;Down 即判定。
            // 正常会话真实输入直达元素,不走 fallback。
            .on_drag(move |s: &mut Candidate, drag, _| match drag.phase {
                rune::Phase::Down => {
                    // drag.x/y 已相对当前绘制元素(轨道)本地,加上轨道原点
                    // 即面板本地;window_point 在向上展开时含顶部留白。
                    let (x, y) = (track.left + drag.x, track.top + drag.y);
                    if x >= cap.left
                        && x <= cap.left + cap.width()
                        && y >= cap.top
                        && y <= cap.top + cap.height()
                    {
                        s.expand_toggle();
                    } else {
                        s.scroll_grab_at(x, y);
                    }
                }
                rune::Phase::Move => s.scroll_drag_to(track.top + drag.y),
                rune::Phase::Up => s.fx.scroll_drag = None,
            });
        if is_rail {
            chev = chev
                .radius(track.width() * 0.5)
                // 轨道自己不变色;hover 透到下面 7px 的滚动条外圈,
                // 滚轮/拖动仍由这条 rail 接收。
                .hover_passes_below();
            if look.high_contrast {
                chev = chev.border(1.0 * scale, rgb(look.palette.text));
            } else {
                chev = chev
                    .fill(tint(0x000000, 0x34))
                    .border(1.0 * scale, tint(0xffffff, 0x14));
            }
        } else {
            chev = chev.radius(track.height() * 0.5);
            let (rest, hover) = if expanded { (0x38, 0x66) } else { (0x00, 0x4d) };
            if !look.high_contrast {
                if rest > 0 {
                    chev = chev.fill(look.tint(look.palette.border, rest));
                }
                chev = chev.hover_fill(look.tint(look.palette.border, hover));
            }
        }
        // 箭头折线钉在顶帽(cap)内,再换算进元素(track)本地坐标。
        let turn = if geom.spec.expand {
            std::f32::consts::PI
        } else {
            0.0
        };
        let [a, b, c] = panel::chevron_points_turn(cap, turn, scale);
        let (a, b, c) = (
            (a.x - track.left, a.y - track.top),
            (b.x - track.left, b.y - track.top),
            (c.x - track.left, c.y - track.top),
        );
        let (color, width) = (
            rgb(if look.high_contrast {
                look.palette.text
            } else {
                look.palette.text_secondary
            }),
            1.6 * scale,
        );
        // 折线画成 canvas 子元素:交互元素自己挂 shape 不渲染(探针对照
        // 实锤,非交互才画);canvas 子节点不受影响,坐标同是 track 本地。
        chev = chev.child(
            canvas(chevron_segment(
                chevron_segment(Shape::new(), a, b, width, color),
                b,
                c,
                width,
                color,
            ))
            .w(track.width())
            .h(track.height()),
        );
        layer = layer.child(chev);
    }
    layer
}

/// Preserve the former rotated capsule's outer endpoints with the vector stroke's round caps.
fn chevron_segment(shape: Shape, a: (f32, f32), b: (f32, f32), width: f32, color: Color) -> Shape {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len = (dx * dx + dy * dy).sqrt().max(0.001);
    let t = (width * 0.5 / len).min(0.49);
    shape.line(
        [a.0 + dx * t, a.1 + dy * t],
        [b.0 - dx * t, b.1 - dy * t],
        width,
        LineCap::Round,
        color,
    )
}

/// 右键菜单:固定形状,外层 10px、行内缩 4px;玻璃上也用实底。
/// 锚在候选格子的 key 上,放不下自动翻到行上、8pt 窗口内钳制
/// (El::anchored);modal 提供外点关闭,行悬停/键盘高亮同享
/// focus_highlight(NSMenu 同款)。回落回调也经 send_pointer 进 Rune
/// 原生命中管线,悬停与点击都由元素树处理;menu_rect 只负责判断锚格
/// 是否还在本页,菜单若已失效就整棵不挂。
fn menu_card(s: &Candidate, geom: &Geom, look: &Look, gidx: usize, text_: &str) -> El {
    let scale = geom.metrics.scale();
    let w = 116.0 * scale;
    let h = panel::menu_height(&geom.metrics);
    let tint = rgb(look.palette.hover);
    let card = col()
        .anchored(
            format!("cell-{}-{gidx}-{text_}", s.comp),
            Side::Bottom,
            Align::Start,
            0.0,
        )
        .anchored_round()
        .hit()
        .w(w)
        .h(h)
        .radius(10.0 * scale)
        .fill(rgb(look.palette.bg))
        .border(1.0 * scale, rgb(look.palette.border))
        .role("menu")
        .focus_group()
        .modal(true, |s: &mut Candidate| s.fx.menu = Menu::Closed);
    let mut items = col()
        .w_full()
        .h_full()
        .padding(4.0 * scale)
        .gap(2.0 * scale);
    for (index, label) in panel::MENU_ITEMS.iter().enumerate() {
        let row = el()
            .w_full()
            .h(26.0 * scale)
            .radius(panel::concentric_radius(10.0 * scale, 4.0 * scale, 0.0))
            .cursor(Cursor::Pointer)
            .role("menuitem")
            .label_static(label)
            .focusable(true)
            .focus_highlight(tint)
            .hover(tint)
            .press_on_down()
            .on_press(move |s: &mut Candidate| s.menu_click(index));
        items = items.child(
            row.child(
                text(*label)
                    .absolute(0.0, ink_y(26.0 * scale, 12.0 * scale))
                    .font(TextStyle::new(12.0 * scale, 400.0))
                    .color(rgb(look.palette.text))
                    .a11y_hidden(),
            ),
        );
    }
    card.child(items)
}

/// 菜单矩形(面板本地逻辑点):与 El::anchored 同一份数学(anchor_rect),
/// 回落注入路径拿它做命中与悬停;锚格不在本页/棋盘时返回 None,
/// 视图不挂菜单(anchored 解析不到锚也会压到零矩形,双保险)。
fn menu_rect(gidx: usize, s: &Candidate, geom: &Geom) -> Option<Rect> {
    let scale = geom.metrics.scale();
    let dpi = s.scale;
    let meas: &dyn Measure = s;
    let expanded = geom.spec.expand && matches!(geom.spec.layout, Layout::Wrap);
    let cells = if expanded {
        panel::grid_cells(&geom.spec, &geom.metrics, meas)
    } else {
        panel::item_rects(&geom.spec, &geom.metrics, meas)
    };
    let cell = if expanded {
        geom.spec
            .grid
            .iter()
            .zip(&cells)
            .find(|(cell, _)| cell.index == gidx)
            .map(|(_, rect)| *rect)?
    } else {
        cells.get(gidx.checked_sub(s.page_start())?).copied()?
    };
    // 面板本地 → 窗口本地(与 body 的 absolute(bx, by) 同一步换算)。
    let bx = (s.fx.placement.panel.0 - s.fx.placement.window.0) as f32 / dpi;
    let by = (s.fx.placement.panel.1 - s.fx.placement.window.1) as f32 / dpi;
    let target = [
        cell.left + bx,
        cell.top + by,
        cell.right + bx,
        cell.bottom + by,
    ];
    let win = (
        s.fx.placement.window.2 as f32 / dpi,
        s.fx.placement.window.3 as f32 / dpi,
    );
    let r = anchor_rect(
        target,
        (116.0 * scale, panel::menu_height(&geom.metrics)),
        Side::Bottom,
        Align::Start,
        0.0,
        win,
    );
    Some(Rect::from_ltrb(r[0] - bx, r[1] - by, r[2] - bx, r[3] - by))
}
