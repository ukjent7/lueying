//! 工具栏的调试快照:独立进程渲染一帧真实工具栏并写 PNG。

#[cfg(debug_assertions)]
use super::*;

use lueying_render::panel::Rect;
use windows::Win32::Foundation::RECT;

/// 调试快照的完整状态:模型、材质与合成背板。
#[cfg(debug_assertions)]
struct ToolbarShot {
    bar: Toolbar,
    material: UiMaterial,
    backdrop: Option<Pixels>,
    env: f32,
    chinese: bool,
}

/// 快照视图:与产品同一条材质与按钮渲染路径,只去掉指针交互。
#[cfg(debug_assertions)]
fn shot_view(s: &ToolbarShot, _: &mut Cx<ToolbarShot>) -> El {
    toolbar_surface(
        ToolbarVisual {
            bar: s.bar,
            appearance: theme::Appearance::Dark,
            material: s.material,
            accent: 0,
            glass: s.backdrop.is_some(),
            frost: 0.0,
            env: s.env,
            phase: 0.0,
            status: Status {
                chinese: s.chinese,
                fullwidth: false,
                punct: true,
                traditional: false,
            },
            backdrop: s.backdrop.as_ref(),
        },
        false,
    )
}

/// 调试快照:独立进程渲染一帧真实工具栏并写 PNG,不建管道、不驻留。
/// 只给 `--visual-toolbar` 用;玻璃场景用确定性的合成背板走同一套光学,
/// 不抓屏。
#[cfg(debug_assertions)]
pub(crate) fn snap(scene: &str, scale: f32, output: String) -> Result<(), String> {
    // 合成背板按物理像素生成;无头 Rune 快照默认设备倍率为 2,这里显式对齐。
    const DEVICE_SCALE: f32 = 2.0;
    let mut bar = Toolbar::at_default(Rect::from_xywh(0.0, 0.0, 1920.0, 1080.0));
    bar.scale = toolbar::clamp_scale(scale);
    let size = bar.size();
    let (material, backdrop, env, chinese) = match scene {
        "ceramic" => (UiMaterial::Ceramic, None, 0.5, true),
        // 无捕获表面的玻璃兜底:同一生产视图路径,只是没有背板可挂。
        "glass-fallback" => (UiMaterial::Glass, None, 0.5, false),
        "glass-dark" | "glass-light" => {
            let (w, h) = (
                (size.0 * DEVICE_SCALE).ceil() as u32,
                (size.1 * DEVICE_SCALE).ceil() as u32,
            );
            let pad = crate::ui::rune::capture_pad(DEVICE_SCALE);
            let (raw_w, raw_h) = (w + 2 * pad as u32, h + 2 * pad as u32);
            let (a, b) = if scene == "glass-light" {
                (208, 255)
            } else {
                (18, 68)
            };
            let stripe = (24.0 * DEVICE_SCALE) as u32;
            let mut raw = Vec::with_capacity((raw_w * raw_h * 4) as usize);
            for y in 0..raw_h {
                for x in 0..raw_w {
                    let v = if ((x + y) / stripe).is_multiple_of(2) {
                        a
                    } else {
                        b
                    };
                    raw.extend_from_slice(&[v, v, v, 255]);
                }
            }
            // 与生产路径同一份原件:捕获尺寸的原始条纹直接入流,
            // 光学在 lens 着色器里。快照看不到 lens 的话此处仍是
            // 条纹原图,便于分辨「捕获层正常、光学缺失」。
            let env = material::ring_luma(&raw, raw_w, raw_h, pad);
            let pixels = Pixels::new();
            pixels.set(raw_w, raw_h, raw);
            (UiMaterial::Glass, Some(pixels), env, true)
        }
        _ => return Err(format!("未知的工具栏快照场景: {scene}")),
    };
    let state = ToolbarShot {
        bar,
        material,
        backdrop,
        env,
        chinese,
    };
    let spec = rune::AppSpec {
        families: ("Noto Sans SC", "Noto Sans SC"),
        ..rune::AppSpec::new(
            "Lueying Toolbar Snapshot",
            size,
            || unreachable!(),
            shot_view,
        )
    };
    rune::App::new(spec)
        .compositor(crate::ui::lens::SurfaceFx::new())
        .init(move || state)
        .args([
            "--snap".to_string(),
            output,
            "--scale".to_string(),
            DEVICE_SCALE.to_string(),
            "--at".to_string(),
            "0.35".to_string(),
        ])
        .try_run()
}

pub(super) fn to_rect(r: RECT) -> Rect {
    Rect {
        left: r.left as f32,
        top: r.top as f32,
        right: r.right as f32,
        bottom: r.bottom as f32,
    }
}
