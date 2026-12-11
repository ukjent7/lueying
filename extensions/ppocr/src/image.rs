//! RGB 图的几何变换与 CHW 预处理;只做双线性缩放,和 OpenCV 的
//! INTER_LINEAR 对齐。缩放、左上角放置与归一化一次完成,不再先分配一张
//! 中间的 u8 缩放图。

use crate::bmp::RgbImage;

/// 源图上的裁剪区域;坐标左闭右开。
#[derive(Clone, Copy)]
pub(crate) struct Region {
    pub(crate) left: usize,
    pub(crate) top: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

impl Region {
    pub(crate) fn full(image: &RgbImage) -> Self {
        Self {
            left: 0,
            top: 0,
            width: image.width,
            height: image.height,
        }
    }

    pub(crate) fn new(
        image: &RgbImage,
        left: usize,
        top: usize,
        right: usize,
        bottom: usize,
    ) -> Option<Self> {
        let right = right.min(image.width);
        let bottom = bottom.min(image.height);
        if left >= right || top >= bottom {
            return None;
        }
        Some(Self {
            left,
            top,
            width: right - left,
            height: bottom - top,
        })
    }
}

/// 把 `region` 缩放到 `width × height`,左上角放进 `canvas_width × canvas_height`
/// 的 BGR 三平面画布;画布其余像素保持归一化零值。
///
/// `normalize(channel, value)` 的 channel 顺序是 B/G/R,直接对应模型输入。
pub(crate) fn prepare_chw(
    image: &RgbImage,
    region: Region,
    width: usize,
    height: usize,
    canvas_width: usize,
    canvas_height: usize,
    normalize: impl Fn(usize, u8) -> f32,
) -> Vec<f32> {
    debug_assert!(width <= canvas_width && height <= canvas_height);
    let plane = canvas_width * canvas_height;
    let mut data = vec![0.0f32; plane * 3];
    for_each_resized(image, region, width, height, |x, y, rgb| {
        let target = y * canvas_width + x;
        data[target] = normalize(0, rgb[2]);
        data[plane + target] = normalize(1, rgb[1]);
        data[plane * 2 + target] = normalize(2, rgb[0]);
    });
    data
}

/// 双线性缩放的唯一采样实现;`put` 收到目标坐标与 RGB 字节。
fn for_each_resized(
    image: &RgbImage,
    region: Region,
    width: usize,
    height: usize,
    mut put: impl FnMut(usize, usize, [u8; 3]),
) {
    if width == 0 || height == 0 || region.width == 0 || region.height == 0 {
        return;
    }
    let scale_x = region.width as f32 / width as f32;
    let scale_y = region.height as f32 / height as f32;
    let max_x = (region.width - 1) as f32;
    let max_y = (region.height - 1) as f32;
    for y in 0..height {
        let source_y = ((y as f32 + 0.5) * scale_y - 0.5).clamp(0.0, max_y);
        let y0 = source_y.floor() as usize;
        let y1 = (y0 + 1).min(region.height - 1);
        let fy = source_y - y0 as f32;
        let top = (region.top + y0) * image.width + region.left;
        let bottom = (region.top + y1) * image.width + region.left;
        for x in 0..width {
            let source_x = ((x as f32 + 0.5) * scale_x - 0.5).clamp(0.0, max_x);
            let x0 = source_x.floor() as usize;
            let x1 = (x0 + 1).min(region.width - 1);
            let fx = source_x - x0 as f32;
            let mut rgb = [0u8; 3];
            for (channel, value) in rgb.iter_mut().enumerate() {
                let top_left = image.pixels[(top + x0) * 3 + channel] as f32;
                let top_right = image.pixels[(top + x1) * 3 + channel] as f32;
                let bottom_left = image.pixels[(bottom + x0) * 3 + channel] as f32;
                let bottom_right = image.pixels[(bottom + x1) * 3 + channel] as f32;
                let upper = top_left + (top_right - top_left) * fx;
                let lower = bottom_left + (bottom_right - bottom_left) * fx;
                *value = (upper + (lower - upper) * fy).round().clamp(0.0, 255.0) as u8;
            }
            put(x, y, rgb);
        }
    }
}

/// 只给测试用的 RGB 缩放包装;生产路径直接用 [`prepare_chw`]。
#[cfg(test)]
pub(crate) fn resize(image: &RgbImage, width: usize, height: usize) -> Vec<u8> {
    if width == image.width && height == image.height {
        return image.pixels.clone();
    }
    let mut out = vec![0u8; width * height * 3];
    for_each_resized(image, Region::full(image), width, height, |x, y, rgb| {
        let target = (y * width + x) * 3;
        out[target..target + 3].copy_from_slice(&rgb);
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: usize, height: usize) -> RgbImage {
        let mut pixels = Vec::with_capacity(width * height * 3);
        for y in 0..height {
            for x in 0..width {
                pixels.extend_from_slice(&[(x * 16) as u8, (y * 16) as u8, 7]);
            }
        }
        RgbImage {
            width,
            height,
            pixels,
        }
    }

    #[test]
    fn same_size_is_identity() {
        let source = image(3, 2);
        assert_eq!(resize(&source, 3, 2), source.pixels);
    }

    #[test]
    fn upscale_keeps_corners() {
        let source = image(2, 2);
        let out = resize(&source, 4, 4);
        assert_eq!(&out[0..3], &[0u8, 0, 7]);
        assert_eq!(&out[out.len() - 3..], &[16u8, 16, 7]);
    }
}
