//! CPU-only 32×32 RGBA8 system tray live mini-graph renderer.
//!
//! Draws crisp bar/sparkline telemetry icons directly into an in-memory RGBA8 buffer
//! with **zero** GPU, D3D11, or DirectComposition usage so Loom preserves its 0% GPU
//! idle footprint while resident in the system tray.

use loom_types::{HistoryRing, PerformanceSlice, TrayMiniGraphMode};
use loom_ui_kit::format_permille;

use crate::i18n;
use crate::shell::brand_icon;

/// Pixel edge length (`32×32` HiDPI) for system tray icons.
pub(crate) const TRAY_ICON_SIZE: usize = 32;

const BG_RGBA: [u8; 4] = [18, 22, 30, 242];
const BORDER_RGBA: [u8; 4] = [74, 86, 108, 230];
const DIVIDER_RGBA: [u8; 4] = [88, 102, 126, 220];

// Crisp high-contrast CPU (Loom sky blue) and Memory (violet) fill/peak colors.
const CPU_FILL_RGBA: [u8; 4] = [14, 165, 233, 215];
const CPU_PEAK_RGBA: [u8; 4] = [125, 211, 252, 255];
const MEM_FILL_RGBA: [u8; 4] = [168, 85, 247, 215];
const MEM_PEAK_RGBA: [u8; 4] = [216, 180, 254, 255];

/// Renders a `32×32` RGBA8 system tray icon for `mode` using purely CPU pixel math.
///
/// When `mode == TrayMiniGraphMode::Off`, returns Loom's standard embedded brand icon.
pub(crate) fn render_tray_mini_graph_rgba(
    mode: TrayMiniGraphMode,
    perf: &PerformanceSlice,
) -> Vec<u8> {
    if mode == TrayMiniGraphMode::Off {
        return brand_icon::render_loom_rgba(TRAY_ICON_SIZE);
    }

    let mut pixels = vec![0u8; TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4];
    draw_rounded_tile(&mut pixels, TRAY_ICON_SIZE, BG_RGBA, BORDER_RGBA);

    // Inner chart area: x in 2..30 (28 columns), y in 2..30 (28 rows).
    let inner_x0 = 2usize;
    let inner_w = TRAY_ICON_SIZE - 4; // 28 columns

    match mode {
        TrayMiniGraphMode::Off => unreachable!(),
        TrayMiniGraphMode::Cpu => {
            let samples =
                extract_recent_samples(&perf.cpu_history, perf.latest.cpu_total_permille, inner_w);
            draw_sparkline_band(
                &mut pixels,
                TRAY_ICON_SIZE,
                inner_x0,
                2,
                TRAY_ICON_SIZE - 2,
                &samples,
                CPU_FILL_RGBA,
                CPU_PEAK_RGBA,
            );
        }
        TrayMiniGraphMode::Memory => {
            let samples =
                extract_recent_samples(&perf.mem_history, perf.latest.mem_util_permille(), inner_w);
            draw_sparkline_band(
                &mut pixels,
                TRAY_ICON_SIZE,
                inner_x0,
                2,
                TRAY_ICON_SIZE - 2,
                &samples,
                MEM_FILL_RGBA,
                MEM_PEAK_RGBA,
            );
        }
        TrayMiniGraphMode::CpuAndMemory => {
            let cpu_samples =
                extract_recent_samples(&perf.cpu_history, perf.latest.cpu_total_permille, inner_w);
            let mem_samples =
                extract_recent_samples(&perf.mem_history, perf.latest.mem_util_permille(), inner_w);
            // Top band: y = 2..15 (13 px), divider at y = 15..17, bottom band: y = 17..30 (13 px).
            draw_sparkline_band(
                &mut pixels,
                TRAY_ICON_SIZE,
                inner_x0,
                2,
                15,
                &cpu_samples,
                CPU_FILL_RGBA,
                CPU_PEAK_RGBA,
            );
            for x in inner_x0..(TRAY_ICON_SIZE - 2) {
                set_pixel(&mut pixels, TRAY_ICON_SIZE, x, 15, DIVIDER_RGBA);
                set_pixel(&mut pixels, TRAY_ICON_SIZE, x, 16, BG_RGBA);
            }
            draw_sparkline_band(
                &mut pixels,
                TRAY_ICON_SIZE,
                inner_x0,
                17,
                TRAY_ICON_SIZE - 2,
                &mem_samples,
                MEM_FILL_RGBA,
                MEM_PEAK_RGBA,
            );
        }
    }

    pixels
}

/// Formats a localized system tray hover tooltip incorporating live CPU / Memory utilization
/// when `mode != TrayMiniGraphMode::Off`.
pub(crate) fn format_tray_tooltip(
    mode: TrayMiniGraphMode,
    perf: Option<&PerformanceSlice>,
) -> String {
    let base = i18n::tr("tray.tooltip");
    let Some(perf) = perf else {
        return base;
    };
    match mode {
        TrayMiniGraphMode::Off => base,
        TrayMiniGraphMode::Cpu => format!(
            "{base} — {} {}",
            i18n::tr("perf.cpu"),
            format_permille(perf.latest.cpu_total_permille)
        ),
        TrayMiniGraphMode::Memory => format!(
            "{base} — {} {}",
            i18n::tr("perf.memory"),
            format_permille(perf.latest.mem_util_permille())
        ),
        TrayMiniGraphMode::CpuAndMemory => format!(
            "{base} — {} {} | {} {}",
            i18n::tr("perf.cpu"),
            format_permille(perf.latest.cpu_total_permille),
            i18n::tr("perf.memory"),
            format_permille(perf.latest.mem_util_permille())
        ),
    }
}

/// Extracts the most recent `width` permille samples from `ring`, left-padding with `None`
/// and falling back to `latest_permille` when the ring has not yet accumulated points.
fn extract_recent_samples(
    ring: &HistoryRing<60>,
    latest_permille: u16,
    width: usize,
) -> Vec<Option<u16>> {
    let mut out = vec![None; width];
    if ring.is_empty() {
        if latest_permille > 0 && width > 0 {
            out[width - 1] = Some(latest_permille.min(1000));
        }
        return out;
    }

    let len = ring.len();
    let take = len.min(width);
    let start_in_ring = len - take;
    let start_in_out = width - take;

    for (i, raw) in ring.iter_ordered().skip(start_in_ring).enumerate() {
        if raw == HistoryRing::<60>::GAP_SENTINEL {
            out[start_in_out + i] = None;
        } else {
            out[start_in_out + i] = Some(raw.min(1000));
        }
    }
    out
}

fn draw_rounded_tile(pixels: &mut [u8], size: usize, bg: [u8; 4], border: [u8; 4]) {
    let max = size.saturating_sub(1);
    for y in 0..size {
        for x in 0..size {
            let corner_dist = (x == 0 || x == max) && (y == 0 || y == max);
            if corner_dist {
                continue;
            }
            let is_border = x == 0
                || x == max
                || y == 0
                || y == max
                || ((x == 1 || x == max - 1) && (y == 1 || y == max - 1));
            set_pixel(pixels, size, x, y, if is_border { border } else { bg });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_sparkline_band(
    pixels: &mut [u8],
    size: usize,
    x0: usize,
    y_top: usize,
    y_bottom_excl: usize,
    samples: &[Option<u16>],
    fill: [u8; 4],
    peak: [u8; 4],
) {
    let band_h = y_bottom_excl.saturating_sub(y_top);
    if band_h == 0 {
        return;
    }
    for (col, sample) in samples.iter().enumerate() {
        let Some(permille) = *sample else {
            continue;
        };
        let x = x0 + col;
        if x >= size {
            break;
        }
        let clamped = u32::from(permille.min(1000));
        let bar_h = if clamped == 0 {
            0
        } else {
            ((clamped * band_h as u32 + 500) / 1000)
                .max(1)
                .min(band_h as u32) as usize
        };
        if bar_h == 0 {
            continue;
        }
        let bar_top = y_bottom_excl - bar_h;
        for y in bar_top..y_bottom_excl {
            let color = if y == bar_top { peak } else { fill };
            set_pixel(pixels, size, x, y, color);
        }
    }
}

#[inline]
fn set_pixel(pixels: &mut [u8], size: usize, x: usize, y: usize, rgba: [u8; 4]) {
    if x < size && y < size {
        let idx = (y * size + x) * 4;
        pixels[idx..idx + 4].copy_from_slice(&rgba);
    }
}

#[cfg(test)]
mod tests {
    use loom_types::{
        HistoryRing, LanguagePreference, PerformanceSlice, SystemPerfSample, TrayMiniGraphMode,
    };

    use super::{
        CPU_FILL_RGBA, CPU_PEAK_RGBA, MEM_FILL_RGBA, MEM_PEAK_RGBA, TRAY_ICON_SIZE,
        format_tray_tooltip, render_tray_mini_graph_rgba,
    };
    use crate::i18n;
    use crate::shell::brand_icon;

    fn count_matching_pixels(rgba: &[u8], target: [u8; 4]) -> usize {
        rgba.as_chunks::<4>()
            .0
            .iter()
            .filter(|px| **px == target)
            .count()
    }

    #[test]
    fn off_mode_matches_embedded_brand_icon_byte_for_byte() {
        let perf = PerformanceSlice::default();
        let off = render_tray_mini_graph_rgba(TrayMiniGraphMode::Off, &perf);
        assert_eq!(off.len(), TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4);
        assert_eq!(off, brand_icon::render_loom_rgba(TRAY_ICON_SIZE));
    }

    #[test]
    fn cpu_memory_and_dual_modes_render_distinct_graphs_and_handle_gaps() {
        let mut low = PerformanceSlice::default();
        low.cpu_history.push(0);
        low.mem_history.push(0);

        let mut high = PerformanceSlice {
            latest: SystemPerfSample {
                cpu_total_permille: 850,
                mem_total_bytes: 16 * 1024 * 1024 * 1024,
                mem_used_bytes: 12 * 1024 * 1024 * 1024,
                ..Default::default()
            },
            ..Default::default()
        };
        for i in 0..20 {
            if i == 10 {
                high.cpu_history.push_gap();
                high.mem_history.push_gap();
            } else {
                high.cpu_history.push(850);
                high.mem_history.push(750);
            }
        }
        assert!(
            high.cpu_history
                .iter_ordered()
                .any(|v| v == HistoryRing::<60>::GAP_SENTINEL)
        );

        let cpu_low = render_tray_mini_graph_rgba(TrayMiniGraphMode::Cpu, &low);
        let cpu_high = render_tray_mini_graph_rgba(TrayMiniGraphMode::Cpu, &high);
        assert_eq!(cpu_high.len(), TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4);
        assert_ne!(cpu_low, cpu_high);
        assert_eq!(count_matching_pixels(&cpu_low, CPU_PEAK_RGBA), 0);
        assert!(count_matching_pixels(&cpu_high, CPU_PEAK_RGBA) >= 19);
        assert!(count_matching_pixels(&cpu_high, CPU_FILL_RGBA) > 100);

        let mem_high = render_tray_mini_graph_rgba(TrayMiniGraphMode::Memory, &high);
        assert_eq!(mem_high.len(), TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4);
        assert_ne!(mem_high, cpu_high);
        assert!(count_matching_pixels(&mem_high, MEM_PEAK_RGBA) >= 19);
        assert!(count_matching_pixels(&mem_high, MEM_FILL_RGBA) > 100);

        let dual = render_tray_mini_graph_rgba(TrayMiniGraphMode::CpuAndMemory, &high);
        assert_eq!(dual.len(), TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4);
        assert!(count_matching_pixels(&dual, CPU_PEAK_RGBA) >= 19);
        assert!(count_matching_pixels(&dual, MEM_PEAK_RGBA) >= 19);
        // Rounded outer corner stays transparent.
        assert_eq!(dual[3], 0);
    }

    #[test]
    fn tooltip_formats_selected_metrics_cleanly() {
        let _guard = i18n::locale_test_lock();
        i18n::apply_locale(LanguagePreference::EnUs);

        let perf = PerformanceSlice {
            latest: SystemPerfSample {
                cpu_total_permille: 325,
                mem_total_bytes: 1000,
                mem_used_bytes: 500,
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(
            format_tray_tooltip(TrayMiniGraphMode::Off, Some(&perf)),
            "Loom Task Manager"
        );
        let cpu_tip = format_tray_tooltip(TrayMiniGraphMode::Cpu, Some(&perf));
        assert!(cpu_tip.contains("CPU 32.5%"), "got: {cpu_tip}");
        let mem_tip = format_tray_tooltip(TrayMiniGraphMode::Memory, Some(&perf));
        assert!(mem_tip.contains("Memory 50.0%"), "got: {mem_tip}");
        let dual_tip = format_tray_tooltip(TrayMiniGraphMode::CpuAndMemory, Some(&perf));
        assert!(
            dual_tip.contains("CPU 32.5%") && dual_tip.contains("Memory 50.0%"),
            "got: {dual_tip}"
        );
    }
}
