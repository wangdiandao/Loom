//! Supersampled procedural renderer for the Loom brand icon ("Folded Pill L"),
//! matching `assets/loom-logo.svg` and `assets/loom.ico` for the system tray and TitleBar.

use std::sync::Arc;

use gpui_kit::RenderImage;
use loom_types::ExeIconRgba;
use loom_ui_kit::rgba_icon_to_render_image;

/// Logical pixel dimensions rendered for the HiDPI TitleBar brand icon (displayed at `18×18` px).
const TITLEBAR_ICON_RENDER_SIZE: usize = 40;

/// Logical pixel dimensions rendered for the HiDPI About & Update dialog brand icon (displayed at `40×40` px).
const ABOUT_ICON_RENDER_SIZE: usize = 80;

#[inline]
fn sd_rounded_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    let ax = qx.max(0.0);
    let ay = qy.max(0.0);
    ax.hypot(ay) + qx.max(qy).min(0.0) - r
}

#[inline]
fn composite_over(dst: [f32; 4], src: [f32; 4]) -> [f32; 4] {
    let sa = src[3];
    let da = dst[3];
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 1e-6 {
        return [0.0; 4];
    }
    let inv = 1.0 / out_a;
    [
        (src[0] * sa + dst[0] * da * (1.0 - sa)) * inv,
        (src[1] * sa + dst[1] * da * (1.0 - sa)) * inv,
        (src[2] * sa + dst[2] * da * (1.0 - sa)) * inv,
        out_a,
    ]
}

#[inline]
fn sample_loom_brand(x: f32, y: f32) -> [f32; 4] {
    // Rounded squircle tile (1.5..62.5, r = 14) with 1.5px subtle border stroke.
    let d_tile = sd_rounded_box(x, y, 32.0, 32.0, 30.5, 30.5, 14.0);
    if d_tile > 0.75 {
        return [0.0; 4];
    }

    let mut col = if d_tile <= 0.0 {
        let t = ((x + y) / 128.0).clamp(0.0, 1.0);
        [
            14.0 + (0.0 - 14.0) * t,
            165.0 + (103.0 - 165.0) * t,
            233.0 + (184.0 - 233.0) * t,
            1.0,
        ]
    } else {
        [0.0; 4]
    };

    if d_tile.abs() <= 0.75 {
        col = composite_over(col, [255.0, 255.0, 255.0, 0.22]);
    }

    // Horizontal translucent pill: x = 15..49, y = 39..52, r = 6.5.
    if sd_rounded_box(x, y, 32.0, 45.5, 17.0, 6.5, 6.5) <= 0.0 {
        col = composite_over(col, [255.0, 255.0, 255.0, 0.55]);
    }

    // Vertical crisp white-to-ice pill: x = 15..28, y = 12..52, r = 6.5.
    if sd_rounded_box(x, y, 21.5, 32.0, 6.5, 20.0, 6.5) <= 0.0 {
        let tv = ((y - 12.0) / 40.0).clamp(0.0, 1.0);
        col = composite_over(
            col,
            [
                255.0 + (224.0 - 255.0) * tv,
                255.0 + (242.0 - 255.0) * tv,
                255.0 + (254.0 - 255.0) * tv,
                1.0,
            ],
        );
    }

    col
}

/// Renders a top-down RGBA8 Loom brand icon at `size × size` pixels using 4×4 supersampling.
pub(crate) fn render_loom_rgba(size: usize) -> Vec<u8> {
    if size == 0 {
        return Vec::new();
    }

    const SS: usize = 4;
    const INV_SS: f32 = 1.0 / (SS as f32);
    const INV_N: f32 = 1.0 / ((SS * SS) as f32);

    let scale = 64.0 / (size as f32);
    let mut pixels = vec![0u8; size * size * 4];

    for py in 0..size {
        for px in 0..size {
            let mut ar = 0.0f32;
            let mut ag = 0.0f32;
            let mut ab = 0.0f32;
            let mut aa = 0.0f32;

            for sy in 0..SS {
                let y = (py as f32 + (sy as f32 + 0.5) * INV_SS) * scale;
                for sx in 0..SS {
                    let x = (px as f32 + (sx as f32 + 0.5) * INV_SS) * scale;
                    let s = sample_loom_brand(x, y);
                    ar += s[0] * s[3];
                    ag += s[1] * s[3];
                    ab += s[2] * s[3];
                    aa += s[3];
                }
            }

            let a_avg = aa * INV_N;
            if a_avg > 1e-6 {
                let inv_a = INV_N / a_avg;
                let idx = (py * size + px) * 4;
                pixels[idx] = (ar * inv_a).round().clamp(0.0, 255.0) as u8;
                pixels[idx + 1] = (ag * inv_a).round().clamp(0.0, 255.0) as u8;
                pixels[idx + 2] = (ab * inv_a).round().clamp(0.0, 255.0) as u8;
                pixels[idx + 3] = (a_avg * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    pixels
}

/// Builds a HiDPI GPUI [`RenderImage`] of the Loom brand icon for synchronous Frame-0 TitleBar rendering.
pub(crate) fn brand_titlebar_render_image() -> Option<Arc<RenderImage>> {
    build_brand_render_image(TITLEBAR_ICON_RENDER_SIZE)
}

/// Builds a HiDPI GPUI [`RenderImage`] of the Loom brand icon for the Settings About card and Update dialog.
pub(crate) fn brand_about_render_image() -> Option<Arc<RenderImage>> {
    build_brand_render_image(ABOUT_ICON_RENDER_SIZE)
}

fn build_brand_render_image(size: usize) -> Option<Arc<RenderImage>> {
    let size_u16 = u16::try_from(size).ok()?;
    let icon = ExeIconRgba {
        width: size_u16,
        height: size_u16,
        rgba: Arc::from(render_loom_rgba(size)),
    };
    rgba_icon_to_render_image(&icon)
}

#[cfg(test)]
mod tests {
    use super::{
        ABOUT_ICON_RENDER_SIZE, TITLEBAR_ICON_RENDER_SIZE, brand_about_render_image,
        brand_titlebar_render_image, render_loom_rgba,
    };

    #[test]
    fn brand_icon_renders_antialiased_folded_pill_l_with_transparent_corners() {
        let size = 32usize;
        let rgba = render_loom_rgba(size);
        assert_eq!(rgba.len(), size * size * 4);

        // Outer top-left corner must be fully transparent (rounded squircle).
        assert_eq!(rgba[3], 0);

        // Vertical stem center (~x=21.5/64 * 32 = 10, y=24/64 * 32 = 12) must be bright white.
        let stem = (12 * size + 10) * 4;
        assert!(rgba[stem] > 235 && rgba[stem + 1] > 240 && rgba[stem + 2] > 245);
        assert_eq!(rgba[stem + 3], 255);

        // Upper-right tile interior (~x=48/64 * 32 = 24, y=20/64 * 32 = 10) must be vibrant Loom blue.
        let tile = (10 * size + 24) * 4;
        assert!(rgba[tile + 2] > rgba[tile] + 120);
        assert_eq!(rgba[tile + 3], 255);

        // Horizontal translucent arm (~x=40/64 * 32 = 20, y=45.5/64 * 32 = 22) must be visibly lighter than blue tile.
        let arm = (22 * size + 20) * 4;
        assert!(rgba[arm] > rgba[tile] + 90);
        assert_eq!(rgba[arm + 3], 255);
    }

    #[test]
    fn titlebar_brand_render_image_has_expected_dimensions() {
        let img = brand_titlebar_render_image().expect("titlebar brand icon should render");
        assert_eq!(img.frame_count(), 1);
        let size = img.size(0);
        assert_eq!(size.width.0 as usize, TITLEBAR_ICON_RENDER_SIZE);
        assert_eq!(size.height.0 as usize, TITLEBAR_ICON_RENDER_SIZE);

        let about = brand_about_render_image().expect("about brand icon should render");
        assert_eq!(about.frame_count(), 1);
        let about_size = about.size(0);
        assert_eq!(about_size.width.0 as usize, ABOUT_ICON_RENDER_SIZE);
        assert_eq!(about_size.height.0 as usize, ABOUT_ICON_RENDER_SIZE);
    }
}
