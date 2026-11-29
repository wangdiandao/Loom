//! Argus-inspired smooth monotone cubic Hermite area plot built on `gpui-kit`'s
//! native [`Plot`] and [`PlotElement`] primitives.
//!
//! Features:
//! - Shape-preserving Fritsch–Carlson monotone cubic Hermite interpolation (never overshoots
//!   `0%`, `100%`, local peaks, or flat baselines).
//! - Gap-aware run splitting (`None` / non-finite sentinels break strokes and fills cleanly).
//! - Continuous horizontal viewport sliding (`view_left..=view_right`) clipped cleanly inside
//!   the plot bounds for frame-paced gliding at the display refresh rate.
//! - Native `gpui-kit` dashed [`Grid`] and interactive [`Tooltip`] / [`CrossLine`] / [`Dot`]
//!   evaluating exact interpolated curve values under the cursor.

use std::rc::Rc;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::plot::tooltip::{CrossLine, Dot, Tooltip, TooltipState};
use gpui_kit::component::plot::{Grid, Plot, PlotElement};
use gpui_kit::{
    AnyElement, App, Bounds, ContentMask, ElementId, Hsla, IntoElement, Path, PathBuilder, Pixels,
    Point, SharedString, Window, linear_color_stop, linear_gradient, point, px,
};

use crate::UNAVAILABLE_LABEL;

/// A single contiguous run of valid `(x, y)` samples paired with their Fritsch–Carlson
/// monotone cubic Hermite tangents `m_i = dy/dx`.
#[derive(Debug, Clone, PartialEq)]
pub struct MonotoneRun {
    /// Strictly increasing sample coordinates `(x, y)`.
    pub points: Vec<(f32, f32)>,
    /// Shape-preserving derivative `dy/dx` at each sample in `points`.
    pub tangents: Vec<f32>,
}

/// Computes Fritsch–Carlson / Fritsch–Butland shape-preserving monotone cubic Hermite
/// tangents (`dy/dx`) for a contiguous run of strictly increasing `(x, y)` points.
///
/// Guarantees:
/// - Zero tangent (`0.0`) at local extrema and flat segments (no overshoot past peaks or floors).
/// - Strict monotonicity on every interval (`a^2 + b^2 <= 9`), ensuring cubic segments stay
///   within `[min(y_i, y_{i+1}), max(y_i, y_{i+1})]`.
pub fn monotone_cubic_tangents(points: &[(f32, f32)]) -> Vec<f32> {
    let n = points.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![0.0];
    }

    let mut spans = Vec::with_capacity(n - 1);
    let mut slopes = Vec::with_capacity(n - 1);
    for pair in points.windows(2) {
        let dx = (pair[1].0 - pair[0].0).max(1e-6);
        spans.push(dx);
        slopes.push((pair[1].1 - pair[0].1) / dx);
    }

    let mut m = vec![0.0f32; n];
    m[0] = slopes[0];
    m[n - 1] = slopes[n - 2];

    for i in 1..n - 1 {
        let d_prev = slopes[i - 1];
        let d_next = slopes[i];
        if d_prev * d_next > 0.0 {
            let w1 = 2.0 * spans[i] + spans[i - 1];
            let w2 = spans[i] + 2.0 * spans[i - 1];
            m[i] = (w1 + w2) / (w1 / d_prev + w2 / d_next);
        }
    }

    // Fritsch–Carlson monotonicity constraint (`alpha^2 + beta^2 <= 9`).
    for i in 0..n - 1 {
        let d = slopes[i];
        if d.abs() < 1e-12 {
            m[i] = 0.0;
            m[i + 1] = 0.0;
            continue;
        }
        let alpha = m[i] / d;
        let beta = m[i + 1] / d;
        let mag_sq = alpha * alpha + beta * beta;
        if mag_sq > 9.0 {
            let tau = 3.0 / mag_sq.sqrt();
            m[i] = tau * alpha * d;
            m[i + 1] = tau * beta * d;
        }
    }

    m
}

/// Splits a gap-aware indexed value slice (`Option<f32>`) into contiguous [`MonotoneRun`]s,
/// breaking whenever a `None` or non-finite sentinel appears.
pub fn split_monotone_runs(values: &[Option<f32>]) -> Vec<MonotoneRun> {
    let mut runs = Vec::new();
    let mut current: Vec<(f32, f32)> = Vec::new();

    for (idx, opt) in values.iter().enumerate() {
        match *opt {
            Some(v) if v.is_finite() => current.push((idx as f32, v)),
            _ => {
                if !current.is_empty() {
                    let pts = std::mem::take(&mut current);
                    let tangents = monotone_cubic_tangents(&pts);
                    runs.push(MonotoneRun {
                        points: pts,
                        tangents,
                    });
                }
            }
        }
    }

    if !current.is_empty() {
        let tangents = monotone_cubic_tangents(&current);
        runs.push(MonotoneRun {
            points: current,
            tangents,
        });
    }

    runs
}

/// Evaluates the monotone cubic Hermite curve defined by `runs` at continuous horizontal
/// coordinate `x`, returning `None` if `x` lies outside all valid runs (e.g. inside a gap).
pub fn eval_monotone_runs(runs: &[MonotoneRun], x: f32) -> Option<f32> {
    for run in runs {
        let pts = &run.points;
        if pts.is_empty() {
            continue;
        }
        let first_x = pts[0].0;
        let last_x = pts[pts.len() - 1].0;
        if x < first_x - 1e-4 || x > last_x + 1e-4 {
            continue;
        }
        if pts.len() == 1 {
            return Some(pts[0].1);
        }

        let right = pts
            .partition_point(|&(px_x, _)| px_x < x)
            .clamp(1, pts.len() - 1);
        let left = right - 1;
        let (x0, y0) = pts[left];
        let (x1, y1) = pts[right];
        let dx = (x1 - x0).max(1e-6);
        let t = ((x - x0) / dx).clamp(0.0, 1.0);
        let t2 = t * t;
        let t3 = t2 * t;
        let m0 = run.tangents[left];
        let m1 = run.tangents[right];

        let val = (2.0 * t3 - 3.0 * t2 + 1.0) * y0
            + (t3 - 2.0 * t2 + t) * dx * m0
            + (-2.0 * t3 + 3.0 * t2) * y1
            + (t3 - t2) * dx * m1;

        return Some(val.clamp(y0.min(y1), y0.max(y1)));
    }
    None
}

/// Single series configuration for [`SmoothAreaPlot`].
#[derive(Clone)]
pub struct SmoothPlotSeries {
    /// Localized display name shown in hover tooltip rows.
    pub name: SharedString,
    /// Precomputed gap-split monotone cubic runs in slot-index space (`0..N`).
    pub runs: Vec<MonotoneRun>,
    /// Stroke color (and base color for vertical area gradient fill).
    pub stroke: Hsla,
    /// Top alpha of the area gradient fill (`0.0..=1.0`).
    pub fill_top_alpha: f32,
    /// Bottom alpha of the area gradient fill (`0.0..=1.0`).
    pub fill_bottom_alpha: f32,
}

impl SmoothPlotSeries {
    /// Creates a new [`SmoothPlotSeries`] from gap-aware slot values (`Option<f32>`).
    pub fn new(
        name: impl Into<SharedString>,
        values: &[Option<f32>],
        stroke: Hsla,
        fill_top_alpha: f32,
        fill_bottom_alpha: f32,
    ) -> Self {
        Self {
            name: name.into(),
            runs: split_monotone_runs(values),
            stroke,
            fill_top_alpha,
            fill_bottom_alpha,
        }
    }

    /// Returns `true` when this series contains no valid data points.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }
}

type TooltipTitleFn = Rc<dyn Fn(f32) -> SharedString>;
type TooltipValueFn = Rc<dyn Fn(usize, f64) -> SharedString>;

/// Argus-inspired smooth monotone cubic Hermite area plot implementing `gpui-kit`'s [`Plot`] trait.
pub struct SmoothAreaPlot {
    id: ElementId,
    series: Vec<SmoothPlotSeries>,
    view_left: f32,
    view_right: f32,
    y_max: f32,
    y_padding_top: f32,
    stroke_width: f32,
    grid: bool,
    grid_rows: usize,
    grid_columns: usize,
    interactive: bool,
    tooltip_title: Option<TooltipTitleFn>,
    tooltip_value: Option<TooltipValueFn>,
}

impl SmoothAreaPlot {
    /// Creates a new [`SmoothAreaPlot`] with unique `id` and `series`.
    pub fn new(id: impl Into<ElementId>, series: Vec<SmoothPlotSeries>) -> Self {
        Self {
            id: id.into(),
            series,
            view_left: 0.0,
            view_right: 59.0,
            y_max: 100.0,
            y_padding_top: 2.0,
            stroke_width: 1.5,
            grid: true,
            grid_rows: 5,
            grid_columns: 6,
            interactive: true,
            tooltip_title: None,
            tooltip_value: None,
        }
    }

    /// Sets the visible horizontal window `[left, right]` in slot-index coordinates.
    pub fn view_window(mut self, left: f32, right: f32) -> Self {
        self.view_left = left;
        self.view_right = if right > left + 1e-4 {
            right
        } else {
            left + 1.0
        };
        self
    }

    /// Sets the fixed Y-axis upper bound (falls back to `100.0` when non-positive or non-finite).
    pub fn y_max(mut self, y_max: f32) -> Self {
        self.y_max = if y_max.is_finite() && y_max > 0.0 {
            y_max
        } else {
            100.0
        };
        self
    }

    /// Sets the top headroom in logical pixels kept clear above `y_max`.
    pub fn y_padding_top(mut self, top: f32) -> Self {
        self.y_padding_top = top.max(0.0);
        self
    }

    /// Sets the curve stroke width in logical pixels (default `1.5`).
    pub fn stroke_width(mut self, width: f32) -> Self {
        self.stroke_width = width.max(0.5);
        self
    }

    /// Enables or disables the dashed background grid.
    pub fn grid(mut self, enabled: bool) -> Self {
        self.grid = enabled;
        self
    }

    /// Configures grid row tick count and vertical column count.
    pub fn grid_divisions(mut self, rows: usize, columns: usize) -> Self {
        self.grid_rows = rows.max(2);
        self.grid_columns = columns;
        self
    }

    /// Enables or disables interactive hover crosshair and tooltip overlay.
    pub fn interactive(mut self, interactive: bool) -> Self {
        self.interactive = interactive;
        self
    }

    /// Sets the tooltip title formatter receiving the continuous `seconds_ago` offset from the right edge.
    pub fn tooltip_title(mut self, f: impl Fn(f32) -> SharedString + 'static) -> Self {
        self.tooltip_title = Some(Rc::new(f));
        self
    }

    /// Sets the tooltip value formatter receiving `(series_index, interpolated_value)`.
    pub fn tooltip_value(mut self, f: impl Fn(usize, f64) -> SharedString + 'static) -> Self {
        self.tooltip_value = Some(Rc::new(f));
        self
    }

    #[inline]
    fn x_to_px(&self, x: f32, width: f32) -> f32 {
        let span = (self.view_right - self.view_left).max(1e-4);
        ((x - self.view_left) / span) * width
    }

    #[inline]
    fn px_to_x(&self, px_x: f32, width: f32) -> f32 {
        let span = (self.view_right - self.view_left).max(1e-4);
        self.view_left + (px_x / width.max(1.0)) * span
    }

    #[inline]
    fn y_to_px(&self, y: f32, height: f32) -> f32 {
        let top = self.y_padding_top.min(height * 0.5);
        let usable = (height - top).max(1.0);
        let clamped = y.clamp(0.0, self.y_max);
        height - (clamped / self.y_max) * usable
    }

    fn build_run_paths(
        &self,
        run: &MonotoneRun,
        bounds: &Bounds<Pixels>,
    ) -> (Option<Path>, Option<Path>) {
        let pts = &run.points;
        if pts.len() < 2 {
            return (None, None);
        }

        let width = bounds.size.width.as_f32();
        let height = bounds.size.height.as_f32();
        if width <= 0.0 || height <= 0.0 {
            return (None, None);
        }

        let origin = bounds.origin;
        // Skip runs completely outside the visible horizontal window (with 1-slot cubic margin).
        if pts[pts.len() - 1].0 < self.view_left - 1.0 || pts[0].0 > self.view_right + 1.0 {
            return (None, None);
        }

        let mut area_builder = PathBuilder::fill();
        let mut line_builder = PathBuilder::stroke(px(self.stroke_width));

        let to_screen = |dx: f32, dy: f32| -> Point<Pixels> {
            point(
                origin.x + px(self.x_to_px(dx, width)),
                origin.y + px(self.y_to_px(dy, height)),
            )
        };

        let start_pt = to_screen(pts[0].0, pts[0].1);
        area_builder.move_to(start_pt);
        line_builder.move_to(start_pt);

        for i in 0..pts.len() - 1 {
            let (x0, y0) = pts[i];
            let (x1, y1) = pts[i + 1];
            let dx = x1 - x0;
            let m0 = run.tangents[i];
            let m1 = run.tangents[i + 1];

            let c1 = to_screen(x0 + dx / 3.0, (y0 + m0 * dx / 3.0).clamp(0.0, self.y_max));
            let c2 = to_screen(x1 - dx / 3.0, (y1 - m1 * dx / 3.0).clamp(0.0, self.y_max));
            let p2 = to_screen(x1, y1);

            area_builder.cubic_bezier_to(p2, c1, c2);
            line_builder.cubic_bezier_to(p2, c1, c2);
        }

        let baseline_y = origin.y + px(height);
        let last_x = origin.x + px(self.x_to_px(pts[pts.len() - 1].0, width));
        let first_x = origin.x + px(self.x_to_px(pts[0].0, width));
        area_builder.line_to(point(last_x, baseline_y));
        area_builder.line_to(point(first_x, baseline_y));
        area_builder.close();

        (area_builder.build().ok(), line_builder.build().ok())
    }
}

impl IntoElement for SmoothAreaPlot {
    type Element = PlotElement<Self>;

    fn into_element(self) -> Self::Element {
        PlotElement::new(self)
    }
}

impl Plot for SmoothAreaPlot {
    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn interactive(&self) -> bool {
        self.interactive
    }

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let width = bounds.size.width.as_f32();
        let height = bounds.size.height.as_f32();
        if width <= 0.0 || height <= 0.0 {
            return;
        }

        if self.grid {
            let y_ticks = self.grid_rows.max(2);
            let top = self.y_padding_top.min(height * 0.5);
            let usable = (height - top).max(1.0);
            let y_positions = (0..y_ticks).map(|i| {
                let frac = i as f32 / (y_ticks - 1) as f32;
                px(top + frac * usable)
            });

            let x_positions: Vec<Pixels> = if self.grid_columns > 0 {
                (0..self.grid_columns)
                    .map(|i| px((i as f32 / self.grid_columns as f32) * width))
                    .collect()
            } else {
                Vec::new()
            };

            Grid::new()
                .x(x_positions)
                .y(y_positions)
                .stroke(cx.theme().border.opacity(0.65))
                .dash_array(&[px(4.), px(4.)])
                .paint(&bounds, window);
        }

        let mask = Some(ContentMask { bounds });
        window.with_content_mask(mask, |window| {
            for series in &self.series {
                if series.is_empty() {
                    continue;
                }
                let fill_bg = linear_gradient(
                    0.0,
                    linear_color_stop(series.stroke.opacity(series.fill_top_alpha), 1.0),
                    linear_color_stop(series.stroke.opacity(series.fill_bottom_alpha), 0.0),
                );
                for run in &series.runs {
                    let (area_path, line_path) = self.build_run_paths(run, &bounds);
                    if let Some(area) = area_path {
                        window.paint_path(area, fill_bg);
                    }
                    if let Some(line) = line_path {
                        window.paint_path(line, series.stroke);
                    }
                }
            }
        });
    }

    fn tooltip_state(
        &self,
        position: Point<Pixels>,
        bounds: Bounds<Pixels>,
        _cx: &App,
    ) -> Option<TooltipState> {
        let width = bounds.size.width.as_f32();
        let height = bounds.size.height.as_f32();
        if width <= 0.0 || height <= 0.0 || self.series.iter().all(SmoothPlotSeries::is_empty) {
            return None;
        }

        let clamped_x = position.x.as_f32().clamp(0.0, width);
        let at_x = self.px_to_x(clamped_x, width);

        let mut dots = Vec::with_capacity(self.series.len());
        for series in &self.series {
            if let Some(val) = eval_monotone_runs(&series.runs, at_x) {
                let y_px = self.y_to_px(val, height);
                dots.push(point(px(clamped_x), px(y_px)));
            }
        }

        if dots.is_empty() {
            return None;
        }

        Some(TooltipState::new(
            clamped_x.round() as usize,
            point(px(clamped_x), position.y),
            dots,
        ))
    }

    fn tooltip(
        &self,
        state: &TooltipState,
        cursor: Point<Pixels>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let width = bounds.size.width.as_f32();
        let height = bounds.size.height.as_f32();
        if width <= 0.0 || height <= 0.0 {
            return None;
        }

        let clamped_x = cursor.x.as_f32().clamp(0.0, width);
        let at_x = self.px_to_x(clamped_x, width);
        let secs_ago = (self.view_right - at_x).max(0.0);

        let dot_stroke = cx.theme().background;
        let mut dots = Vec::with_capacity(self.series.len());
        let mut tooltip = Tooltip::new(cursor, bounds.size)
            .gap(px(8.))
            .glide(false)
            .cross_line(CrossLine::new(point(px(clamped_x), state.cross_line.y)).height(height));

        if let Some(ref title_fn) = self.tooltip_title {
            tooltip = tooltip.title(title_fn(secs_ago));
        }

        let mut any_valid = false;
        for (idx, series) in self.series.iter().enumerate() {
            let value_opt = eval_monotone_runs(&series.runs, at_x);
            if let Some(val) = value_opt {
                any_valid = true;
                dots.push(
                    Dot::new(point(px(clamped_x), px(self.y_to_px(val, height))))
                        .size(px(7.))
                        .halo(px(14.))
                        .stroke(dot_stroke)
                        .fill(series.stroke),
                );
            }
            let value_text: SharedString = match value_opt {
                Some(v) => match &self.tooltip_value {
                    Some(fmt) => fmt(idx, f64::from(v)),
                    None => SharedString::from(format!("{v:.1}%")),
                },
                None => SharedString::new_static(UNAVAILABLE_LABEL),
            };
            tooltip = tooltip.row(series.stroke, series.name.clone(), value_text);
        }

        if !any_valid {
            return None;
        }

        tooltip = tooltip.dots(dots);
        Some(tooltip.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monotone_cubic_preserves_peaks_and_never_overshoots_bounds() {
        let values = [
            Some(0.0),
            Some(0.0),
            Some(100.0),
            Some(100.0),
            Some(15.0),
            Some(80.0),
            Some(0.0),
            Some(0.0),
        ];
        let runs = split_monotone_runs(&values);
        assert_eq!(runs.len(), 1);

        // Exact sample values preserved at integer indices.
        for (i, v) in values.iter().enumerate() {
            let evaluated = eval_monotone_runs(&runs, i as f32).expect("sample value present");
            assert!(
                (evaluated - v.unwrap()).abs() < 1e-4,
                "at index {i}: expected {}, got {evaluated}",
                v.unwrap()
            );
        }

        // Intermediate points stay strictly within neighboring segment bounds (zero overshoot!).
        for step in 0..=700 {
            let x = step as f32 / 100.0;
            let val = eval_monotone_runs(&runs, x).expect("in-range x evaluates");
            let left = (x.floor() as usize).min(values.len() - 1);
            let right = (x.ceil() as usize).min(values.len() - 1);
            let lo = values[left].unwrap().min(values[right].unwrap());
            let hi = values[left].unwrap().max(values[right].unwrap());
            assert!(
                val >= lo - 1e-4 && val <= hi + 1e-4,
                "overshoot at x={x}: {val} outside [{lo}, {hi}]"
            );
        }
    }

    #[test]
    fn gap_sentinels_split_runs_cleanly_and_return_none_in_gaps() {
        let values = [
            None,
            Some(10.0),
            Some(30.0),
            None,
            Some(f32::NAN),
            Some(50.0),
            Some(70.0),
        ];
        let runs = split_monotone_runs(&values);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].points, vec![(1.0, 10.0), (2.0, 30.0)]);
        assert_eq!(runs[1].points, vec![(5.0, 50.0), (6.0, 70.0)]);

        assert_eq!(eval_monotone_runs(&runs, 0.5), None);
        assert!(eval_monotone_runs(&runs, 1.5).is_some());
        assert_eq!(eval_monotone_runs(&runs, 3.5), None);
        assert!(eval_monotone_runs(&runs, 5.5).is_some());
    }
}
