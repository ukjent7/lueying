//! 选中胶囊的共享材质:候选窗与设置预览共用。
//!
//! 胶囊中心保持不透明的主题色,文字对比不被高光稀释;黑瓷只在
//! 共享面上另加轻微的瓷质棱线与同色阴影。

use lueying_render::panel::{self, Rect};
use rune::{Color, El, el};

/// 一个已定位的选中胶囊背景。调用方负责 key、即时形态切换与命中/语义;
/// 这个元素只负责视觉,不暴露辅助功能节点。
pub fn selection_capsule(rect: Rect, scale: f32, fill: Color, high_contrast: bool) -> El {
    let radius = panel::capsule_radius(rect.width(), rect.height());
    let capsule = el()
        .absolute(rect.left, rect.top)
        .w(rect.width())
        .h(rect.height())
        .radius(radius)
        .fill(fill)
        .a11y_hidden();
    if high_contrast {
        return capsule;
    }

    let stroke = scale.max(0.75);
    // 候选窗不做全窗光照:黑瓷与玻璃里它都是踏实的实色元件。
    // 保留上下棱线只做塑形。
    capsule.border_gradient(stroke, Color::WHITE.alpha(0.34), Color::BLACK.alpha(0.14))
}
