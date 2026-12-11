//! det 预处理:等比缩放、ImageNet 归一化、BGR/CHW 排布。
//!
//! det 模型的虚拟尺寸在 tract 里推不动(多尺度上采样后接 Concat),
//! 所以输入固定成 960×960 的画布:长边缩到 960、左上角放置,其余用
//! 归一化零值填充。两轴比例分开返回,后处理按各自比例换回原图。

use crate::bmp::RgbImage;
use crate::image;

/// det 模型编译时钉死的输入边长。
pub(crate) const SIDE: usize = 960;

pub(crate) struct DetInput {
    pub(crate) data: Vec<f32>,
    pub(crate) scale_x: f32,
    pub(crate) scale_y: f32,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

pub(crate) fn prepare(image: &RgbImage) -> DetInput {
    let (source_width, source_height) = (image.width, image.height);
    let ratio = (SIDE as f32 / source_width.max(source_height) as f32).min(1.0);
    let width = ((source_width as f32 * ratio).round() as usize).clamp(1, SIDE);
    let height = ((source_height as f32 * ratio).round() as usize).clamp(1, SIDE);
    // PaddleOCR 的 DecodeImage 用 BGR,归一化均值按 B/G/R 顺序套用。
    let mean = [0.485f32, 0.456, 0.406];
    let std = [0.229f32, 0.224, 0.225];
    let data = image::prepare_chw(
        image,
        image::Region::full(image),
        width,
        height,
        SIDE,
        SIDE,
        |channel, value| (value as f32 / 255.0 - mean[channel]) / std[channel],
    );
    DetInput {
        data,
        scale_x: width as f32 / source_width as f32,
        scale_y: height as f32 / source_height as f32,
        width: SIDE,
        height: SIDE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: usize, height: usize) -> RgbImage {
        RgbImage {
            width,
            height,
            pixels: vec![0u8; width * height * 3],
        }
    }

    #[test]
    fn canvas_is_fixed_and_content_is_scaled_down() {
        let input = prepare(&image(1920, 1080));
        assert_eq!((input.width, input.height), (SIDE, SIDE));
        assert!((input.scale_x - 0.5).abs() < 1e-6);
        assert!((input.scale_y - 0.5).abs() < 1e-6);
        assert_eq!(input.data.len(), SIDE * SIDE * 3);
        // 540 行以下都是填充,归一化零值。
        let plane = SIDE * SIDE;
        assert_eq!(input.data[2 * plane + 959 * SIDE], 0.0);
    }

    #[test]
    fn small_image_keeps_scale_one_and_pads() {
        let input = prepare(&image(100, 50));
        assert_eq!((input.width, input.height), (SIDE, SIDE));
        assert!((input.scale_x - 1.0).abs() < 1e-6);
        assert!((input.scale_y - 1.0).abs() < 1e-6);
        let plane = SIDE * SIDE;
        assert_eq!(input.data[500 * SIDE], 0.0);
        assert_eq!(input.data[plane + 50 * SIDE], 0.0);
    }

    #[test]
    fn black_pixels_use_bgr_imagenet_mean() {
        let input = prepare(&image(32, 32));
        let plane = SIDE * SIDE;
        assert!((input.data[0] + 2.1179).abs() < 1e-3);
        assert!((input.data[plane] + 2.0357).abs() < 1e-3);
        assert!((input.data[plane * 2] + 1.8044).abs() < 1e-3);
    }

    fn solid(width: usize, height: usize, rgb: [u8; 3]) -> RgbImage {
        RgbImage {
            width,
            height,
            pixels: rgb.repeat(width * height),
        }
    }

    fn expected_content(source_width: usize, source_height: usize) -> (usize, usize) {
        let ratio = (SIDE as f32 / source_width.max(source_height) as f32).min(1.0);
        (
            ((source_width as f32 * ratio).round() as usize).clamp(1, SIDE),
            ((source_height as f32 * ratio).round() as usize).clamp(1, SIDE),
        )
    }

    fn generated_dimensions() -> Vec<(usize, usize)> {
        let mut rng = crate::test_support::Rng::new(0x1987_0dea);
        let mut dimensions = vec![
            (1, 1),
            (1, SIDE),
            (SIDE, 1),
            (SIDE - 1, SIDE),
            (SIDE, SIDE - 1),
            (SIDE, SIDE),
            (SIDE + 1, 1),
            (1, SIDE + 1),
            (SIDE + 1, SIDE - 1),
            (SIDE - 1, SIDE + 1),
            (SIDE * 2, SIDE + 1),
            (SIDE + 1, SIDE * 2),
        ];
        for _ in 0..6 {
            dimensions.push((1 + rng.below(SIDE * 2), 1 + rng.below(SIDE * 2)));
        }
        dimensions
    }

    fn assert_close(actual: f32, expected: f32, context: &str) {
        let tolerance = expected.abs().max(1.0) * 1e-6;
        assert!(
            (actual - expected).abs() < tolerance,
            "{context}: {actual} != {expected}"
        );
    }

    #[test]
    fn generated_dimensions_keep_fixed_canvas_and_upper_left_padding() {
        let mut rng = crate::test_support::Rng::new(0x4e0c_913e);
        let mean = [0.485f32, 0.456, 0.406];
        let std = [0.229f32, 0.224, 0.225];
        for (source_width, source_height) in generated_dimensions() {
            let rgb = [rng.byte(), rng.byte(), rng.byte()];
            let input = prepare(&solid(source_width, source_height, rgb));
            let (content_width, content_height) = expected_content(source_width, source_height);
            let plane = SIDE * SIDE;
            assert_eq!((input.width, input.height), (SIDE, SIDE));
            assert_eq!(input.data.len(), plane * 3);
            let expected = [
                (rgb[2] as f32 / 255.0 - mean[0]) / std[0],
                (rgb[1] as f32 / 255.0 - mean[1]) / std[1],
                (rgb[0] as f32 / 255.0 - mean[2]) / std[2],
            ];
            // 内容从左上角开始,三个平面都按 B/G/R 放入。
            assert_close(input.data[0], expected[0], "top-left B");
            assert_close(input.data[plane], expected[1], "top-left G");
            assert_close(input.data[plane * 2], expected[2], "top-left R");
            let last = (content_height - 1) * SIDE + content_width - 1;
            assert_close(input.data[last], expected[0], "last content B");
            assert_close(input.data[plane + last], expected[1], "last content G");
            assert_close(input.data[plane * 2 + last], expected[2], "last content R");
            // 内容区之外必须是归一化零值,不能把右/下列挤进画布。
            for y in 0..SIDE {
                let start = if y < content_height { content_width } else { 0 };
                for x in start..SIDE {
                    let target = y * SIDE + x;
                    assert_eq!(input.data[target], 0.0, "B padding at {x},{y}");
                    assert_eq!(input.data[plane + target], 0.0, "G padding at {x},{y}");
                    assert_eq!(input.data[plane * 2 + target], 0.0, "R padding at {x},{y}");
                }
            }
        }
    }

    #[test]
    fn generated_dimensions_map_canvas_coordinates_back_to_source() {
        for (source_width, source_height) in generated_dimensions() {
            let input = prepare(&solid(source_width, source_height, [17, 34, 51]));
            let (content_width, content_height) = expected_content(source_width, source_height);
            assert_close(
                input.scale_x,
                content_width as f32 / source_width as f32,
                "scale_x",
            );
            assert_close(
                input.scale_y,
                content_height as f32 / source_height as f32,
                "scale_y",
            );
            for fraction in [0.25f32, 0.5, 0.75] {
                let mapped_x = (content_width as f32 * fraction) / input.scale_x;
                let mapped_y = (content_height as f32 * fraction) / input.scale_y;
                assert!(
                    (mapped_x - source_width as f32 * fraction).abs() <= 0.51,
                    "{source_width}x{source_height} x {fraction}: {mapped_x}"
                );
                assert!(
                    (mapped_y - source_height as f32 * fraction).abs() <= 0.51,
                    "{source_width}x{source_height} y {fraction}: {mapped_y}"
                );
            }
            assert_close(
                content_width as f32 / input.scale_x,
                source_width as f32,
                "right edge",
            );
            assert_close(
                content_height as f32 / input.scale_y,
                source_height as f32,
                "bottom edge",
            );
        }
    }
}
