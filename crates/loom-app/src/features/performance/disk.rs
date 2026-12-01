//! Disk detail pane for the Performance view (active time %, stepped Read/Write chart, latency, specs).

use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::{StyledExt as _, h_flex, v_flex};
use gpui_kit::{
    Context, InteractiveElement as _, IntoElement, ParentElement as _, SharedString, Styled as _,
    div,
};
use loom_types::{DiskDeviceSlice, PlatformKind};
use loom_ui_kit::{
    LoomSemanticColors, format_bytes, format_latency_us, format_permille, format_rate_bytes_per_sec,
};

use crate::features::performance::PerformanceView;
use crate::features::performance::cache::PerformanceSeriesCache;
use crate::features::performance::charts::{
    ChartRenderStyle, MetricStat, SpecRow, build_dual_throughput_area_chart,
    build_percent_area_chart, chart_frame, copy_summary_menu_item, device_header,
    format_stepped_ceiling_label, legend_swatch, metrics_two_column_panel, non_empty_arc_shared,
};
use crate::i18n;

/// Renders the physical Disk (`Disk 0..N`) detail pane.
pub(crate) fn render_disk_detail(
    disk: &DiskDeviceSlice,
    platform_kind: PlatformKind,
    chart_style: ChartRenderStyle,
    cache: &mut PerformanceSeriesCache,
    colors: &LoomSemanticColors,
    cx: &mut Context<PerformanceView>,
) -> impl IntoElement {
    let unavailable = i18n::tr("perf.unavailable");
    let title = i18n::perf_disk_title(disk.index, disk.drive_letters.as_ref());
    let media_label = i18n::disk_media_type_label(disk.media_type);
    let model = non_empty_arc_shared(&disk.model, &unavailable);

    let mut badges = h_flex().items_center().gap_1p5().child(
        div()
            .px_2()
            .py_0p5()
            .rounded_sm()
            .bg(colors.chart_disk.opacity(0.16))
            .text_xs()
            .font_medium()
            .text_color(colors.chart_disk)
            .child(media_label.clone()),
    );
    if disk.circuit_open {
        badges = badges.child(
            div()
                .px_2()
                .py_0p5()
                .rounded_sm()
                .bg(colors.status_hung_bg)
                .text_xs()
                .font_medium()
                .text_color(colors.status_hung_fg)
                .child(i18n::tr("perf.disk_circuit_open")),
        );
    }

    let active_points = cache.disk_active(disk).to_vec();
    let active_chart = build_percent_area_chart(
        SharedString::from(format!("perf-disk-active-{}", disk.index)),
        active_points,
        i18n::tr("perf.disk_active_time"),
        colors.chart_disk,
        true,
        chart_style,
    );

    let transfer = cache.disk_transfer(disk);
    let scale_label = format_stepped_ceiling_label(transfer.y_max_unit, transfer.unit_label);
    let y_max_unit = transfer.y_max_unit as f32;
    let divisor = transfer.divisor;
    let transfer_points = transfer.points.clone();

    let read_label = i18n::tr("perf.disk_read");
    let write_label = i18n::tr("perf.disk_write");
    let transfer_chart = build_dual_throughput_area_chart(
        SharedString::from(format!("perf-disk-transfer-{}", disk.index)),
        transfer_points,
        y_max_unit,
        read_label.clone(),
        colors.chart_disk,
        write_label.clone(),
        colors.chart_disk_write,
        move |val| format_rate_bytes_per_sec((val.max(0.0) * divisor) as u64),
        chart_style,
    );
    let transfer_legend = vec![
        legend_swatch(read_label, colors.chart_disk, colors).into_any_element(),
        legend_swatch(write_label, colors.chart_disk_write, colors).into_any_element(),
    ];

    let capacity_str = if disk.capacity_bytes > 0 {
        format_bytes(disk.capacity_bytes)
    } else {
        unavailable.clone()
    };
    let drive_letters_str = non_empty_arc_shared(&disk.drive_letters, &unavailable);

    let left_stats = vec![
        MetricStat::new(
            i18n::tr("perf.disk_active_time"),
            format_permille(disk.active_time_permille),
        ),
        MetricStat::new(
            i18n::tr("perf.disk_avg_response"),
            format_latency_us(disk.avg_response_us),
        ),
        MetricStat::new(
            i18n::tr("perf.disk_read_speed"),
            format_rate_bytes_per_sec(disk.read_bytes_per_sec),
        ),
        MetricStat::new(
            i18n::tr("perf.disk_write_speed"),
            format_rate_bytes_per_sec(disk.write_bytes_per_sec),
        ),
    ];

    let mut right_specs = vec![SpecRow::new(i18n::tr("perf.disk_capacity"), capacity_str)];
    if platform_kind == PlatformKind::Windows {
        right_specs.push(SpecRow::new(
            i18n::tr("perf.disk_drive_letters"),
            drive_letters_str,
        ));
    } else if !disk.drive_letters.trim().is_empty() {
        right_specs.push(SpecRow::new(
            i18n::tr("perf.disk_volumes"),
            drive_letters_str,
        ));
    }
    right_specs.push(SpecRow::new(i18n::tr("perf.disk_type"), media_label));

    let weak_ctx = cx.entity().downgrade();
    v_flex()
        .id(SharedString::from(format!(
            "perf-disk-detail-{}",
            disk.index
        )))
        .w_full()
        .gap_4()
        .child(device_header(
            title,
            model,
            Some(badges.into_any_element()),
            colors,
        ))
        .child(chart_frame(
            i18n::tr("perf.disk_active_chart"),
            "100%",
            Vec::new(),
            colors.chart_disk,
            175.0,
            active_chart,
            colors,
        ))
        .child(chart_frame(
            i18n::tr("perf.disk_transfer_chart"),
            scale_label,
            transfer_legend,
            colors.chart_disk,
            155.0,
            transfer_chart,
            colors,
        ))
        .child(metrics_two_column_panel(left_stats, right_specs, colors))
        .context_menu(move |menu, _window, _cx| menu.item(copy_summary_menu_item(weak_ctx.clone())))
}
