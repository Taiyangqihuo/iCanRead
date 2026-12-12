use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::component::chart::{AreaChart, CandlestickChart, LineChart};

use crate::decode::ENVELOPE_THRESHOLD_NS;
use crate::synced_chart::{ChartData, ChartInner, MeanLine, PanHandler, SyncedChart, ZoomHandler};
use crate::time::{TimePrecision, format_axis_timestamp, format_timestamp};

use super::*;

const MAX_DRAW_POINTS: usize = 2000;
const RAW_SWITCH_NS: u64 = 30 * 60 * 1_000_000_000;
const CANDLE_ENTER_NS: u64 = 48 * 60 * 60 * 1_000_000_000;
const CANDLE_EXIT_NS: u64 = 12 * 60 * 60 * 1_000_000_000;
const AXIS_HOUR_NS: u64 = 4 * 60 * 60 * 1_000_000_000;
const AXIS_MINUTE_NS: u64 = 10 * 60 * 1_000_000_000;
const CHART_PADDING: f32 = 32.;

impl CanReadApp {
    pub(super) fn full_time_range(&self) -> Option<(u64, u64)> {
        match (self.time_start_ns, self.time_end_ns) {
            (Some(start), Some(end)) => Some((start, end)),
            _ => None,
        }
    }

    pub(super) fn time_range(&self) -> Option<(u64, u64)> {
        let tab = self.active_tab()?;
        if let (Some(start), Some(end)) = (tab.view_start_ns, tab.view_end_ns) {
            return Some((start, end));
        }
        self.full_time_range()
    }

    pub(super) fn update_chart_mode(&mut self) -> ChartMode {
        let Some((start, end)) = self.time_range() else {
            return ChartMode::Raw;
        };
        let duration = end.saturating_sub(start);
        let Some(tab) = self.active_tab_mut() else {
            return ChartMode::Raw;
        };

        let mode = match tab.display_mode {
            ChartMode::Raw if duration >= ENVELOPE_THRESHOLD_NS => ChartMode::Envelope,
            ChartMode::Envelope if duration <= RAW_SWITCH_NS => ChartMode::Raw,
            ChartMode::Envelope if duration >= CANDLE_ENTER_NS => ChartMode::Candle,
            ChartMode::Candle if duration <= CANDLE_EXIT_NS => ChartMode::Envelope,
            mode => mode,
        };
        tab.display_mode = mode;
        mode
    }

    pub(super) fn zoom_time_axis(&mut self, anchor: f32, event: &ScrollEvent) {
        let delta_y = match event.delta {
            ScrollDelta::Lines(point) => point.y,
            ScrollDelta::Pixels(point) => point.y.as_f32() / 16.0,
        };
        if delta_y == 0. {
            return;
        }

        let Some((full_start, full_end)) = self.full_time_range() else {
            return;
        };
        let Some((start, end)) = self.time_range() else {
            return;
        };

        let full_len = full_end - full_start;
        let factor = if delta_y > 0. { 0.8 } else { 1.25 };
        let len = (((end - start) as f64 * factor).round() as u64)
            .clamp(1_000_000, full_len.max(1_000_000));

        if len >= full_len {
            let Some(tab) = self.active_tab_mut() else {
                return;
            };
            tab.view_start_ns = Some(full_start);
            tab.view_end_ns = Some(full_end);
            return;
        }

        let anchor = anchor.clamp(0.0, 1.0) as f64;
        let anchor_time = start as f64 + (end - start) as f64 * anchor;
        let max_start = (full_end - len) as f64;
        let next_start = (anchor_time - len as f64 * anchor)
            .clamp(full_start as f64, max_start)
            .round() as u64;
        let next_end = (next_start + len).min(full_end);

        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        tab.view_start_ns = Some(next_start);
        tab.view_end_ns = Some(next_end);
    }

    pub(super) fn pan_time_axis(&mut self, delta_ratio: f32) {
        let Some((full_start, full_end)) = self.full_time_range() else {
            return;
        };
        let Some((start, end)) = self.time_range() else {
            return;
        };

        let len = end - start;
        if len == 0 || len >= full_end - full_start {
            return;
        }

        let shift = -(delta_ratio as f64 * len as f64) as i128;
        let min_start = full_start as i128;
        let max_start = (full_end - len) as i128;
        let next_start = (start as i128 + shift).clamp(min_start, max_start) as u64;
        let next_end = (next_start + len).min(full_end);

        let Some(tab) = self.active_tab_mut() else {
            return;
        };
        tab.view_start_ns = Some(next_start);
        tab.view_end_ns = Some(next_end);
    }

    pub(super) fn jump_chart_to(&mut self, timestamp_ns: u64, cx: &mut Context<Self>) {
        let Some(index) = self.table_source_index() else {
            return;
        };

        let full_range = self.full_time_range();
        let current_len = self
            .tabs
            .get(index)
            .and_then(|tab| tab.view_start_ns.zip(tab.view_end_ns))
            .map(|(start, end)| end.saturating_sub(start))
            .unwrap_or(60_000_000_000);

        let (start, mut end) = match full_range {
            Some((full_start, full_end)) => {
                let len = current_len.min(full_end.saturating_sub(full_start)).max(1);
                let half = len / 2;
                let start = timestamp_ns.saturating_sub(half).max(full_start);
                let end = (start + len).min(full_end);
                (start, end)
            }
            None => (
                timestamp_ns.saturating_sub(30_000_000_000),
                timestamp_ns + 30_000_000_000,
            ),
        };
        if end <= start {
            end = start + 1;
        }

        if let Some(tab) = self.tabs.get_mut(index) {
            tab.view_start_ns = Some(start);
            tab.view_end_ns = Some(end);
        }

        self.active_tab = index;
        *self.hover_state.borrow_mut() = HoverState::default();
        *self.pan_state.borrow_mut() = PanState::default();
        self.table_rows_dirty = true;
        cx.notify();
    }

    pub(super) fn chart_area(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let mode = self.update_chart_mode();
        if self.visible_signal_indices().is_empty() {
            return v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_color(cx.theme().muted_foreground)
                        .child("在左侧信号树中勾选信号后绘图"),
                )
                .into_any_element();
        }

        let Some(catalog) = self.catalog.as_ref() else {
            return div().into_any_element();
        };

        let order = Rc::new(self.visible_signal_indices());
        let colors = order
            .iter()
            .enumerate()
            .map(|(position, index)| (*index, chart_color(cx, position)))
            .collect::<HashMap<_, _>>();
        let labels = order
            .iter()
            .filter_map(|index| {
                catalog.signals.get(*index).map(|signal| {
                    let label = if signal.unit.is_empty() {
                        signal.name.clone()
                    } else {
                        format!("{} [{}]", signal.name, signal.unit)
                    };
                    (*index, SharedString::from(label))
                })
            })
            .collect::<HashMap<_, _>>();
        let cache = match mode {
            ChartMode::Raw => &self.raw_cache,
            ChartMode::Envelope => &self.envelope_cache,
            ChartMode::Candle => &self.hourly_cache,
        };
        let time_range = self.time_range();
        let axis_precision = match time_range {
            Some((start, end)) if end.saturating_sub(start) >= AXIS_HOUR_NS => TimePrecision::Hour,
            Some((start, end)) if end.saturating_sub(start) >= AXIS_MINUTE_NS => {
                TimePrecision::Minute
            }
            _ => TimePrecision::Millisecond,
        };
        let chart_width =
            (window.viewport_size().width.as_f32() - LEFT_PANEL_WIDTH - CHART_PADDING).max(200.);
        let axis_tick_count = axis_tick_count(chart_width, axis_precision);
        let mut visible_points = HashMap::new();
        for &index in order.iter() {
            let Some(points) = cache.get(&index) else {
                continue;
            };
            let slice = match time_range {
                Some((start, end)) => {
                    let from = points.partition_point(|point| point.timestamp_ns < start);
                    let to = points.partition_point(|point| point.timestamp_ns <= end);
                    &points[from..to]
                }
                None => points.as_slice(),
            };
            let points = match mode {
                ChartMode::Raw => raw_render_points(slice, axis_precision),
                ChartMode::Envelope | ChartMode::Candle => slice
                    .iter()
                    .map(|point| axis_point(point, axis_precision))
                    .collect(),
            };
            visible_points.insert(index, Rc::new(points));
        }

        let data = Rc::new(ChartData {
            points: visible_points,
            labels,
            colors,
        });

        let app = cx.weak_entity();
        let zoom: ZoomHandler = Rc::new(move |anchor, event, _window, cx| {
            if event.control
                && let Some(app) = app.upgrade()
            {
                app.update(cx, |this, cx| {
                    this.zoom_time_axis(anchor, event);
                    cx.notify();
                });
            }
        });
        let app = cx.weak_entity();
        let pan: PanHandler = Rc::new(move |delta, _window, cx| {
            if let Some(app) = app.upgrade() {
                app.update(cx, |this, cx| {
                    this.pan_time_axis(delta);
                    cx.notify();
                });
            }
        });
        let mut charts = v_flex().gap_4();
        let mut has_chart = false;

        for &index in order.iter() {
            if !cache.contains_key(&index) {
                continue;
            }
            let Some(signal) = catalog.signals.get(index) else {
                continue;
            };

            has_chart = true;
            let title = format!("{} [{}] · 时间", signal.name, signal.unit);
            let color = data
                .colors
                .get(&index)
                .copied()
                .unwrap_or(cx.theme().chart_1);
            let visible = data.points.get(&index).cloned().unwrap_or_default();
            let inner = match mode {
                ChartMode::Raw => ChartInner::Line(
                    LineChart::new(visible.as_ref().clone())
                        .id(("signal-chart", index))
                        .x(|point: &ChartPoint| point.time.clone())
                        .tooltip_title(full_time_label)
                        .y(|point: &ChartPoint| point.value)
                        .linear()
                        .x_tick_count(axis_tick_count)
                        .stroke(color)
                        .name(signal.name.clone()),
                ),
                ChartMode::Envelope => ChartInner::Envelope(
                    AreaChart::new(visible.as_ref().clone())
                        .id(("signal-chart", index))
                        .x(|point: &ChartPoint| point.time.clone())
                        .tooltip_title(full_time_label)
                        .y(|point: &ChartPoint| point.max)
                        .name("max")
                        .stroke(color.opacity(0.35))
                        .fill(color.opacity(0.16))
                        .linear()
                        .y(|point: &ChartPoint| point.min)
                        .name("min")
                        .stroke(color.opacity(0.35))
                        .fill(cx.theme().background)
                        .linear()
                        .y(|point: &ChartPoint| point.value)
                        .name("mean")
                        .stroke(color)
                        .fill(cx.theme().transparent)
                        .linear()
                        .x_tick_count(axis_tick_count),
                ),
                ChartMode::Candle => {
                    let tick_margin = visible.len().div_ceil(axis_tick_count).max(1);

                    let range_chart = CandlestickChart::new(visible.as_ref().clone())
                        .id(("signal-chart", index))
                        .x(|point: &ChartPoint| point.time.clone())
                        .tooltip_title(full_time_label)
                        .open(|point: &ChartPoint| point.min)
                        .high(|point: &ChartPoint| point.max)
                        .low(|point: &ChartPoint| point.min)
                        .close(|point: &ChartPoint| point.max)
                        .bullish(color.opacity(0.35))
                        .bearish(color.opacity(0.35))
                        .body_width_ratio(0.35)
                        .tick_margin(tick_margin);

                    let mean_chart = MeanLine::new(visible.as_ref().clone(), color);

                    ChartInner::CandleRange(range_chart, mean_chart)
                }
            };

            charts = charts.child(v_flex().gap_2().child(div().text_sm().child(title)).child(
                div().h(px(180.)).w_full().child(SyncedChart::new(
                    inner,
                    index,
                    index,
                    data.clone(),
                    order.clone(),
                    self.hover_state.clone(),
                    Some(zoom.clone()),
                    Some(pan.clone()),
                    self.pan_state.clone(),
                )),
            ));
        }

        if !has_chart {
            let message = if self.is_decoding {
                "正在扫描信号..."
            } else {
                "没有匹配到可绘制的数据"
            };

            return v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(div().text_color(cx.theme().muted_foreground).child(message))
                .into_any_element();
        }

        let body = if self.is_decoding {
            charts.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("正在扫描新增信号..."),
            )
        } else {
            charts
        };

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scrollbar()
            .child(body)
            .into_any_element()
    }
}

fn chart_color(cx: &mut Context<CanReadApp>, position: usize) -> Hsla {
    match position % 5 {
        0 => cx.theme().chart_1,
        1 => cx.theme().chart_2,
        2 => cx.theme().chart_3,
        3 => cx.theme().chart_4,
        _ => cx.theme().chart_5,
    }
}

fn raw_render_points(points: &[ChartPoint], precision: TimePrecision) -> Vec<ChartPoint> {
    if points.len() <= MAX_DRAW_POINTS {
        return points
            .iter()
            .map(|point| axis_point(point, precision))
            .collect();
    }

    let step = points.len().div_ceil(MAX_DRAW_POINTS);
    let mut result = Vec::with_capacity(MAX_DRAW_POINTS + 1);
    for index in (0..points.len()).step_by(step) {
        result.push(axis_point(&points[index], precision));
    }
    if let Some(last) = points.last()
        && result
            .last()
            .is_none_or(|point| point.timestamp_ns != last.timestamp_ns)
    {
        result.push(axis_point(last, precision));
    }
    result
}

fn axis_point(point: &ChartPoint, precision: TimePrecision) -> ChartPoint {
    ChartPoint {
        timestamp_ns: point.timestamp_ns,
        time: format_axis_timestamp(point.timestamp_ns, point.has_date, precision),
        has_date: point.has_date,
        value: point.value,
        min: point.min,
        max: point.max,
        count: point.count,
    }
}

fn axis_tick_count(width: f32, precision: TimePrecision) -> usize {
    let label_chars = match precision {
        TimePrecision::Millisecond => 23.,
        TimePrecision::Minute => 16.,
        TimePrecision::Hour => 13.,
    };
    (width / (label_chars * 5.2 + 12.)).floor().clamp(2., 6.) as usize
}

fn full_time_label(point: &ChartPoint) -> SharedString {
    format_timestamp(
        point.timestamp_ns,
        point.has_date,
        TimePrecision::Millisecond,
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::axis_tick_count;
    use crate::time::TimePrecision;

    #[test]
    fn axis_tick_count_follows_width() {
        assert_eq!(axis_tick_count(300., TimePrecision::Millisecond), 2);
        assert!(
            axis_tick_count(900., TimePrecision::Hour) > axis_tick_count(400., TimePrecision::Hour)
        );
    }
}
