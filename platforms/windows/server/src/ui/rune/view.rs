//! 候选窗控件树:条/棋盘、控制轨、菜单与量字。

use super::placement::candidate_radius;
use super::*;

/// 每帧重建候选窗的控件树;几何全部来自 panel.rs,所指即所画。
pub(super) fn view(s: &Candidate, cx: &mut rune::Cx<Candidate>) -> El {
    let high_contrast = matches!(
        s.appearance,
        lueying_server::theme::Appearance::HighContrast
    );
    // 减少动态效果用 poll 的运行时读取(s.fx.reduce);host 的建窗
    // 快照可能落后于刚改的系统设置。用户关闭特效与高对比同样走即时档,
    // 不把空间移动强加给关动效的人。
    cx.reduced_motion(high_contrast || s.fx.reduce || !s.effects());
    if s.fx.last.is_none() {
        return el();
    }
    let Some(geom) = &s.geom else {
        return el();
    };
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
    let (w, h) = (
        s.fx.placement.panel.2 as f32 / dpi,
        s.fx.placement.panel.3 as f32 / dpi,
    );
    if glass && let Some(backdrop) = &s.backdrop {
        root = root.child(lueying_server::candidate_panel::optics(
            backdrop,
            Rect::from_xywh(bx, by, w, h),
            radius,
            capture_pad(dpi) as f32 / dpi,
            s.fx.above == Some(true),
            s.frost,
            s.glass_env,
        ));
    }
    let body_frame = col()
        .absolute(bx, by)
        .w(w)
        .h(h)
        // 条↔棋盘共用 keyed 祖先,选中胶囊和格子可以沿用各自的节点。
        .key("body")
        .hit()
        .drawn_rect_into(&s.state.candidate_drawn)
        // 入场:从光标侧滑入并淡入;挂载过渡只在 animated 提交里播,
        // fresh 路径显式打 tx.animated()。顺带盖住复显首帧的透明空窗。
        .transition(Transition::offset(0.0, 6.0).combined(Transition::opacity()))
        .motion(motion::SETTLE)
        .on_wheel(|s: &mut Candidate, e, _| s.on_wheel_points(e.dy))
        .on_secondary_press_local(|s: &mut Candidate, p, _| s.on_secondary(p.x, p.y));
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
        glass_ink: glass.then_some(&s.glass_ink),
        panel_size: (w, h),
    };
    let mut body =
        lueying_server::candidate_panel::shell(body_frame, radius, scale, &look, s.material, glass);
    if let Some(last) = &s.fx.last
        && last.view.candidates.is_empty()
        && let Some(nav) = last.readings
    {
        // Keep the wheel target, without creating a numbered or clickable slot.
        let font = 14.0 * scale / dpi;
        body = body.child(
            text(nav.empty_hint())
                .absolute(14.0 * scale / dpi, ink_y(h, font))
                .font(TextStyle::new(font, 400.0))
                .color(look.word_ink(false, false)),
        );
    } else {
        body = body.child(content(s, geom, &look));
    }
    root = root.child(body);
    if let Menu::Open { gidx, text, .. } = &s.fx.menu
        && s.fx
            .last
            .as_ref()
            .is_some_and(|last| last.view.candidates.get(*gidx) == Some(text))
        && menu_rect(*gidx, s, geom).is_some()
    {
        root = root.child(menu_card(s, geom, &look, *gidx));
    }
    root
}

/// 面板内容:固定条或展开棋盘,加右侧控制轨与条尾箭头。
fn content(s: &Candidate, geom: &Geom, look: &Look) -> El {
    let meas: &dyn Measure = s;
    // 条与棋盘共用同一层视口:格子与字的父路径两侧一致,key 才能跨翻转
    // 持久。选中胶囊和选中格共用一条曲线,只在棋盘出现的槽位原地进出。
    // 形态切换时视口即时落位,格子显式启用动画。
    let expanded = geom.spec.expand && matches!(geom.spec.layout, Layout::Wrap);
    // 只有普通动效里的条→棋盘切换让新进场格子延迟淡入:持久格子立即
    // 飞行,棋盘滚动、减动效与静态快照都不等待。
    let reveal_new = expanded && s.fx.form_changed && !s.fx.reduce && s.effects();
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
    // key 钉住视口身份:选中胶囊在它前面来去,没 key 时它的父内 index
    // 跟着挪=每帧重挂载。翻页不在这里做推入:视口是持久节点,Rune 的
    // presence transition 不会作用到新插入的页格子;翻页内容与选中同帧
    // 落位,避免胶囊跨页盖住别的候选。
    viewport = viewport.key("viewport");
    if s.fx.form_changed {
        viewport = viewport.instant_changes();
    }
    // 格子直接采用发布时缓存的同一份矩形:命中、选中胶囊与绘制不再有
    // 第二套 flex 重排;条尾留白、非标准倍率与残缺棋盘的末行因此逐项一致。
    let mut flow = el().key("flow").absolute(0.0, 0.0).w_full().h_full();
    if expanded {
        for ((candidate, rect), label) in geom
            .spec
            .grid
            .iter()
            .zip(&geom.grid_cells)
            .zip(&geom.grid_labels)
        {
            let cell = cell_el(CellEl {
                s,
                geom,
                look,
                candidate: &candidate.text,
                rect: *rect,
                selected: candidate.selected,
                index: candidate.index,
                label,
            })
            .paint_order(i16::from(candidate.selected));
            let held = slot_above_capsule(s, candidate.index);
            let cell = if candidate.selected || held {
                // 选中格提到胶囊上方:邻居格仍垫在胶囊下,形变途中不会
                // 出现白字压在蓝底上;选中字自身保持可读。刚离开的那一格
                // 在胶囊飞走前也留在上面,否则字会被蓝底盖没。
                cell.raise()
            } else {
                cell
            };
            let cell = if reveal_new && !candidate.selected && !held {
                // asymmetric 沿用插入侧的弹簧对;退出单拍改成 NONE,收起时
                // 棋盘-only 格子当帧消失,不留全亮残影。
                let mut transition =
                    Transition::asymmetric(Transition::opacity(), Transition::none());
                transition.springs.exit = rune::Spring::NONE;
                cell.transition(transition).enter_delay(0.12)
            } else {
                cell
            };
            flow = flow.child(cell);
        }
    } else {
        let page_start = s.page_start();
        flow = lueying_server::candidate_panel::item_rows(
            flow,
            &geom.spec,
            &geom.metrics,
            meas,
            look,
            true,
            |index, item, rect| {
                let gidx = page_start + index;
                (
                    item_frame(
                        s,
                        look,
                        item,
                        &Cell {
                            rect,
                            index,
                            gidx,
                            hovered: s.fx.hover == Some(index),
                        },
                    ),
                    format!("word-{}-{gidx}-{}", s.comp, item.text),
                )
            },
        );
    }
    viewport = viewport.child(flow);
    // 选中胶囊垫在格子下,和视口同属页级 stage(父路径一致才持久);
    // 中心保持实心主题色,黑瓷只有轻棱线;高对比直接用系统
    // 选中实底/字色,不加装饰。
    // 页级 stage:页面内容与选中胶囊同属一棵 keyed 子树,换页时一起
    // 退出/进入。这样胶囊不需要跨页飞,选中文字也始终在同一个位移里。
    let mut stage = el()
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .key(format!("page-{}-{}", s.comp, s.fx.page_epoch));
    // 页级推入用固定方向(新页从右侧、旧页向左侧),保证旧页在退出
    // 时也有同一条过渡;首帧组合不播,避免和窗口入场叠在一起。
    let slide_ready =
        s.fx.page_epoch > 0 || s.fx.since.is_some_and(|start| s.fx.now - start > 0.05);
    if slide_ready {
        stage = stage.transition(Transition::push(Edge::Trailing));
    }
    // 视口先画,胶囊后画:飞行时非选中格文字被蓝底盖住,而不是白字
    // 压在胶囊上;选中格自己 raise 到胶囊上方。
    stage = stage.child(viewport);
    if let Some(rect) = s.fx.sel_rect {
        // 位置与尺寸一起走选中格的 SETTLE 曲线,让胶囊两侧贴住格子。
        let mut capsule = lueying_server::candidate_panel::selected_face(rect, scale, look)
            .key("face")
            .motion(motion::SETTLE)
            .transition(Transition::none());
        if geom.grid_scrolled {
            capsule = capsule.instant_changes();
        }
        if !expanded && let Some(index) = geom.spec.items.iter().position(|item| item.selected) {
            // 序号画在胶囊自己的圆角裁剪内:换页/形变时跟随蓝底,
            // 不会像选中格里的序号那样跨到蓝边外。
            capsule = capsule.clip_rounded(panel::capsule_radius(rect.width(), rect.height()));
            capsule = capsule.child(
                text(format!("{}", index + 1))
                    .absolute(
                        panel::ITEM_PAD * scale,
                        panel::ink_y(rect.height(), geom.metrics.small),
                    )
                    .w(20.0 * scale)
                    .key("sel-index")
                    .transition(Transition::none())
                    .font(TextStyle::new(geom.metrics.small, 400.0))
                    .color(look.selected_ink)
                    .a11y_hidden(),
            );
        }
        stage = stage.child(capsule);
    }
    // 控制轨不属于页面内容,翻页时保持不动。
    let mut layer = el().w_full().h_full();
    layer = layer.child(stage);
    layer = layer.child(control_tree(s, geom, look));
    layer
}

/// 胶囊飞行途中,上一格还要画在蓝底上面。
fn slot_above_capsule(s: &Candidate, gidx: usize) -> bool {
    s.fx.lifted
        .is_some_and(|(slot, until)| slot == gidx && s.fx.now < until)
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
fn item_frame(s: &Candidate, look: &Look, item: &Item, at: &Cell) -> El {
    let Cell {
        rect,
        index,
        gidx,
        hovered,
    } = *at;
    let mut cell = col()
        .absolute(rect.left, rect.top)
        .w(rect.width())
        .h(rect.height())
        .radius(rect.height() * 0.5)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(item.text.clone())
        // key 持久身份:无 key 的格子 id 会被回收,撞上退出中节点的
        // id 就继承它在途的动画位置。同一 comp/全局序号在条↔棋盘是
        // 同一格;正文不写进 key,换字只重挂字节点。裁成胶囊,淡出的
        // 旧字停在格子里,不会画到蓝底外面。视口即时落位时,格子显式
        // 回到 animated 车道,与选中胶囊共用 SETTLE 矩形轨迹。
        // transition 关闭,格子进出不叠淡影。
        .key(format!("cell-{}-{gidx}", s.comp))
        .animated_changes()
        .motion(motion::SETTLE)
        .transition(Transition::none())
        .clip_rounded(rect.height() * 0.5)
        .paint_order(i16::from(item.selected))
        .press_on_down()
        .on_press(move |s: &mut Candidate| s.pick_slot(index));
    // 格子本身透明不可见;动画只搬矩形,不画额外出入场。悬停只给
    // 细 rim,不再填第二个实底胶囊:选中在指针下移动时也不会出现双 pill。
    if !item.selected {
        let hover = if look.dark_at(rect) {
            Color::WHITE.alpha(0.28)
        } else {
            look.tint(look.palette.hover, 0xaa)
        };
        cell = if hovered {
            cell.border(1.0, hover)
        } else {
            cell.border(1.0, Color::TRANSPARENT).hover_border(hover)
        };
    }
    if item.selected || slot_above_capsule(s, gidx) {
        // 与棋盘同一层序:选中字提到胶囊上方,邻居文字留在胶囊下面。
        // 上一格在胶囊飞出它的范围之前也保持抬起。
        cell = cell.raise();
    }
    cell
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
    let Some(cap) = panel::chevron_rect(&geom.spec, &geom.metrics, meas) else {
        return layer;
    };
    let expanded = geom.spec.expand && matches!(geom.spec.layout, Layout::Wrap);
    // cap 与 rail 圆心同 x,收起目标就是缩回顶帽。
    let track = rail.unwrap_or(cap);
    let to_rail = rail.is_some();
    let anim = !s.fx.reduce && !look.high_contrast && s.effects();
    let morph = if to_rail {
        motion::REFLOW
    } else {
        motion::SNAP
    };

    let hover_w = panel::SCROLLBAR_HOVER * scale;
    let idle_w = panel::SCROLLBAR_IDLE * scale;
    let collapsed_bar =
        Rect::from_xywh(cap.center_x() - hover_w * 0.5, cap.center_y(), hover_w, 0.0);
    let (bar, thumb, bar_core_w, thumb_core_w) = if to_rail
        && let Some(scroll) = geom.spec.scroll
        // 视觉宽度用悬停态几何;命中仍由 panel 的 16px 隐形区负责。
        && let Some((bar, thumb)) =
            panel::scrollbar_rects(scroll, geom.width, geom.height, &geom.metrics, true)
    {
        let (bar_core, thumb_core) =
            panel::scrollbar_rects(scroll, geom.width, geom.height, &geom.metrics, false)
                .unwrap_or((bar, thumb));
        (bar, thumb, bar_core.width(), thumb_core.width())
    } else {
        // 无真实滚动轨时不卸载节点:外轨与滑块都缩成顶帽中心的一条
        // 零高目标, keyed 子树在两种形态间连续回收。
        (collapsed_bar, collapsed_bar, idle_w, idle_w)
    };

    let mut surface = el()
        .key("chev-surface")
        .absolute(track.left, track.top)
        .w(track.width())
        .h(track.height())
        .radius(track.width() * 0.5)
        .clip_rounded(track.width() * 0.5)
        .transition(Transition::none())
        .a11y_hidden();
    surface = if anim {
        surface.animated_changes().frame_motion(morph)
    } else {
        surface.instant_changes()
    };

    // 坐标以视觉 rail 的当前目标左上角为本地原点。悬停加宽不重跑 view:
    // 外层 7px 透明命中框只点亮外圈,内层 3px 是静止态实心条。
    let mut track_el = el()
        .key("track")
        .absolute(bar.left - track.left, bar.top - track.top)
        .w(bar.width())
        .h(bar.height())
        .radius(bar.width() * 0.5)
        .transition(Transition::none())
        .a11y_hidden()
        .child(
            el().absolute((bar.width() - bar_core_w) * 0.5, 0.0)
                .w(bar_core_w)
                .h_full()
                .radius(bar_core_w * 0.5)
                .fill(if look.high_contrast {
                    rgb(look.palette.bg)
                } else {
                    look.tint(look.palette.text_tertiary, 0x40)
                })
                .a11y_hidden(),
        );
    if to_rail {
        track_el = track_el.hit().hover(if look.high_contrast {
            rgb(look.palette.bg)
        } else {
            look.tint(look.palette.text_tertiary, 0x22)
        });
    }
    if !anim {
        track_el = track_el.instant_changes();
    } else if s.fx.form_changed {
        track_el = track_el.frame_motion(morph);
    }

    let thumb_top =
        s.fx.scroll_drag
            .as_ref()
            .filter(|_| to_rail)
            .map_or(thumb.top, |drag| {
                drag.top.clamp(bar.top, bar.bottom - thumb.height())
            });
    let mut thumb_el = el()
        .key("grid-thumb")
        .absolute(thumb.left - track.left, thumb_top - track.top)
        .w(thumb.width())
        .h(thumb.height())
        .radius(thumb.width() * 0.5)
        .transition(Transition::none())
        .a11y_hidden()
        .child(
            el().absolute((thumb.width() - thumb_core_w) * 0.5, 0.0)
                .w(thumb_core_w)
                .h_full()
                .radius(thumb_core_w * 0.5)
                .fill(if look.high_contrast || look.dark_at(thumb) {
                    look.control_ink(thumb)
                } else {
                    look.tint(look.palette.text_tertiary, 0xbb)
                })
                .a11y_hidden(),
        );
    if to_rail {
        thumb_el = thumb_el.hit().hover(if look.high_contrast {
            rgb(look.palette.text)
        } else {
            look.tint(look.palette.text_tertiary, 0x33)
        });
    }
    if !anim || s.fx.scroll_drag.is_some() {
        thumb_el = thumb_el.instant_changes();
    } else if s.fx.form_changed {
        thumb_el = thumb_el.frame_motion(morph);
    } else {
        // 普通滚动保持原有的先后缘弹簧;形态切换才改用父级同一个 morph,
        // 并被父级圆角裁剪,末端不会先弹出尚未长成的轨道。
        thumb_el = thumb_el.motion(THUMB_LEAD).lead(THUMB_LEAD, THUMB_TRAIL);
    }

    // 展开态原本的黑色轨道罩面/描边作为持久装饰层最后盖上;收起时只把
    // 不透明度归零,不卸载,形态两端都保持同一棵子树。
    let mut scrim = el()
        .key("rail-scrim")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .radius(track.width() * 0.5)
        .opacity(if to_rail { 1.0 } else { 0.0 })
        .transition(Transition::none())
        .a11y_hidden();
    if look.high_contrast {
        scrim = scrim.border(1.0 * scale, rgb(look.palette.text));
    } else {
        scrim = scrim
            .fill(tint(0x000000, 0x34))
            .border(1.0 * scale, tint(0xffffff, 0x14));
    }

    layer = layer.child(surface.child(track_el).child(thumb_el).child(scrim));

    // 轨道按自身的形变接收拖动，箭头在上层独立命中。
    let mut rail_hit = el()
        .absolute(track.left, track.top)
        .w(track.width())
        .h(track.height())
        .radius(track.width() * 0.5)
        .key("rail-hit")
        .transition(Transition::none())
        .a11y_hidden();
    if anim {
        rail_hit = rail_hit.animated_changes().frame_motion(morph);
    } else {
        rail_hit = rail_hit.instant_changes();
    }
    if to_rail {
        rail_hit = rail_hit
            .cursor(Cursor::Pointer)
            .hover_passes_below()
            .on_drag(move |s: &mut Candidate, drag, tx| match drag.phase {
                rune::Phase::Down => {
                    let (x, y) = (track.left + drag.x, track.top + drag.y);
                    let window_y = drag.window_point()[1];
                    tx.read_elements(move |s: &mut Candidate, elements, tx| {
                        let shown = elements
                            .iter()
                            .find(|el| !el.exiting && el.key.as_deref() == Some("grid-thumb"))
                            .map(|el| (y + el.rect[1] - window_y, el.rect[3]));
                        if s.scroll_grab_at(x, y, shown) {
                            tx.instant();
                        }
                    });
                }
                rune::Phase::Move => {
                    if s.fx.scroll_drag.is_some() {
                        s.scroll_drag_to(track.top + drag.start_y + drag.dy);
                        tx.instant();
                    }
                }
                rune::Phase::Up => {
                    if s.fx.scroll_drag.take().is_some() {
                        tx.animated();
                    }
                }
            });
    }
    layer = layer.child(rail_hit);

    let mut chev = el()
        .absolute(cap.left, cap.top)
        .w(cap.width())
        .h(cap.height())
        .radius(cap.width() * 0.5)
        .cursor(Cursor::Pointer)
        .role("button")
        .label_static(if expanded {
            "收起候选窗"
        } else {
            "展开候选窗"
        })
        .key("chev")
        .transition(Transition::none())
        .press_on_down()
        .on_press(|s: &mut Candidate| s.expand_toggle());
    if anim {
        chev = chev.animated_changes();
    } else {
        chev = chev.instant_changes();
    }
    if !to_rail {
        let (rest, hover) = if expanded { (0x38, 0x66) } else { (0x00, 0x4d) };
        if !look.high_contrast {
            if rest > 0 {
                chev = chev.fill(look.tint(look.palette.border, rest));
            }
            chev = chev.hover_fill(look.tint(look.palette.border, hover));
        }
    }

    layer = layer.child(chev);

    lueying_server::candidate_panel::chevron_arms(
        layer,
        cap,
        scale,
        expanded,
        anim,
        look.control_ink(cap),
    )
}

/// 右键菜单:固定形状,外层 10px、行内缩 4px;玻璃上也用实底。
/// 锚在候选格子的 key 上,放不下自动翻到行上、8pt 窗口内钳制
/// (El::anchored);modal 提供外点关闭,行悬停/键盘高亮同享
/// focus_highlight(NSMenu 同款)。回落回调也经 send_pointer 进 Rune
/// 原生命中管线,悬停与点击都由元素树处理;menu_rect 只负责判断锚格
/// 是否还在本页,菜单若已失效就整棵不挂。
fn menu_card(s: &Candidate, geom: &Geom, look: &Look, gidx: usize) -> El {
    let scale = geom.metrics.scale();
    let w = 116.0 * scale;
    let h = panel::menu_height(&geom.metrics);
    let tint = rgb(look.palette.hover);
    let card = col()
        .anchored(
            format!("cell-{}-{gidx}", s.comp),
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
        .raise()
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
    let cell = if expanded {
        geom.spec
            .grid
            .iter()
            .zip(&geom.grid_cells)
            .find(|(cell, _)| cell.index == gidx)
            .map(|(_, rect)| *rect)?
    } else {
        let cells = panel::item_rects(&geom.spec, &geom.metrics, meas);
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
