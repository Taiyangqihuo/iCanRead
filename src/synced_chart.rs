use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::{
    component::{
        ActiveTheme,
        chart::{AreaChart, CandlestickChart, LineChart},
        plot::{
            Curve, Plot, PlotAppear, PlotElement, PlotHover, TooltipState, axis_gutter,
            scale::{Scale, ScaleBand, ScaleLinear},
            shape::Line,
            tooltip::{CrossLine, Dot, Tooltip},
        },
    },
    *,
};

use crate::decode::ChartPoint;

#[derive(Default)]
pub struct HoverState {
    pub active_chart: Option<usize>,
    pub timestamp_ns: Option<u64>,
    pub cursor_x: f32,
}

#[derive(Clone)]
pub struct ChartData {
    pub points: HashMap<usize, Rc<Vec<ChartPoint>>>,
    pub labels: HashMap<usize, SharedString>,
    pub colors: HashMap<usize, Hsla>,
}

pub enum ChartInner {
    Line(LineChart<ChartPoint, String, f64>),
    Envelope(AreaChart<ChartPoint, String, f64>),
    CandleRange(CandlestickChart<ChartPoint, String, f64>, MeanLine),
}

pub struct MeanLine {
    data: Vec<ChartPoint>,
    color: Hsla,
}

impl MeanLine {
    pub fn new(data: Vec<ChartPoint>, color: Hsla) -> Self {
        Self { data, color }
    }
}

impl IntoElement for MeanLine {
    type Element = PlotElement<Self>;

    fn into_element(self) -> Self::Element {
        PlotElement::new(self)
    }
}

impl Plot for MeanLine {
    fn prepaint(
        &mut self,
        _bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Vec<AnyElement> {
        Vec::new()
    }

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, _cx: &mut App) {
        if self.data.len() < 2 {
            return;
        }

        let height = bounds.size.height.as_f32() - axis_gutter(px(10.));
        let x = ScaleBand::new(
            self.data.iter().map(|point| point.time.clone()),
            [0., bounds.size.width.as_f32()],
        )
        .max_band_width(30.)
        .padding_inner(0.4)
        .padding_outer(0.2);
        let band_width = x.band_width();
        let y = ScaleLinear::new(
            self.data.iter().flat_map(|point| [point.max, point.min]),
            [height, 10.],
        );
        let points = self
            .data
            .iter()
            .filter_map(|point| {
                Some((
                    x.tick(&point.time)? + band_width / 2.,
                    y.tick(&point.value)?,
                ))
            })
            .collect::<Vec<_>>();

        Line::new()
            .data(points)
            .x(|(x, _)| Some(*x))
            .y(|(_, y)| Some(*y))
            .stroke(self.color.opacity(0.65))
            .stroke_width(px(2.))
            .curve(Curve::Linear)
            .paint(&bounds, window);
    }

    fn interactive(&self) -> bool {
        false
    }
}

impl ChartInner {
    fn prepaint(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<AnyElement> {
        match self {
            Self::Line(chart) => Plot::prepaint(chart, bounds, window, cx),
            Self::Envelope(chart) => Plot::prepaint(chart, bounds, window, cx),
            Self::CandleRange(range, mean) => {
                let mut children = Plot::prepaint(range, bounds, window, cx);
                children.extend(Plot::prepaint(mean, bounds, window, cx));
                children
            }
        }
    }

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        match self {
            Self::Line(chart) => Plot::paint(chart, bounds, window, cx),
            Self::Envelope(chart) => Plot::paint(chart, bounds, window, cx),
            Self::CandleRange(range, mean) => {
                Plot::paint(range, bounds, window, cx);
                Plot::paint(mean, bounds, window, cx);
            }
        }
    }

    fn id(&self) -> Option<ElementId> {
        match self {
            Self::Line(chart) => Plot::id(chart),
            Self::Envelope(chart) => Plot::id(chart),
            Self::CandleRange(range, _) => Plot::id(range),
        }
    }

    fn accessibility_label(&self) -> Option<SharedString> {
        match self {
            Self::Line(chart) => Plot::accessibility_label(chart),
            Self::Envelope(chart) => Plot::accessibility_label(chart),
            Self::CandleRange(range, _) => Plot::accessibility_label(range),
        }
    }

    fn interactive(&self) -> bool {
        match self {
            Self::Line(chart) => Plot::interactive(chart),
            Self::Envelope(chart) => Plot::interactive(chart),
            Self::CandleRange(range, _) => Plot::interactive(range),
        }
    }

    fn appear(&mut self, appear: PlotAppear, window: &mut Window, cx: &mut App) {
        match self {
            Self::Line(chart) => Plot::appear(chart, appear, window, cx),
            Self::Envelope(chart) => Plot::appear(chart, appear, window, cx),
            Self::CandleRange(range, mean) => {
                Plot::appear(range, appear.clone(), window, cx);
                Plot::appear(mean, appear, window, cx);
            }
        }
    }

    fn appear_generation(&self) -> Option<u64> {
        match self {
            Self::Line(chart) => Plot::appear_generation(chart),
            Self::Envelope(chart) => Plot::appear_generation(chart),
            Self::CandleRange(range, _) => Plot::appear_generation(range),
        }
    }

    fn tooltip_state(
        &self,
        position: Point<Pixels>,
        bounds: Bounds<Pixels>,
        cx: &App,
    ) -> Option<TooltipState> {
        match self {
            Self::Line(chart) => Plot::tooltip_state(chart, position, bounds, cx),
            Self::Envelope(chart) => Plot::tooltip_state(chart, position, bounds, cx),
            Self::CandleRange(range, _) => Plot::tooltip_state(range, position, bounds, cx),
        }
    }

    fn hover(&mut self, hover: Option<&PlotHover>, window: &mut Window, cx: &mut App) {
        match self {
            Self::Line(chart) => Plot::hover(chart, hover, window, cx),
            Self::Envelope(chart) => Plot::hover(chart, hover, window, cx),
            Self::CandleRange(range, _) => Plot::hover(range, hover, window, cx),
        }
    }
}

pub type ZoomHandler = Rc<dyn Fn(f32, &ScrollEvent, &mut Window, &mut App)>;
pub type PanHandler = Rc<dyn Fn(f32, &mut Window, &mut App)>;

#[derive(Default)]
pub struct PanState {
    pub active_chart: Option<usize>,
    pub last_x: f32,
}

pub struct SyncedChart {
    inner: ChartInner,
    chart_id: usize,
    signal_index: usize,
    data: Rc<ChartData>,
    order: Rc<Vec<usize>>,
    hover: Rc<RefCell<HoverState>>,
    zoom: Option<ZoomHandler>,
    pan: Option<PanHandler>,
    pan_state: Rc<RefCell<PanState>>,
}

impl SyncedChart {
    pub fn new(
        inner: ChartInner,
        chart_id: usize,
        signal_index: usize,
        data: Rc<ChartData>,
        order: Rc<Vec<usize>>,
        hover: Rc<RefCell<HoverState>>,
        zoom: Option<ZoomHandler>,
        pan: Option<PanHandler>,
        pan_state: Rc<RefCell<PanState>>,
    ) -> Self {
        Self {
            inner,
            chart_id,
            signal_index,
            data,
            order,
            hover,
            zoom,
            pan,
            pan_state,
        }
    }

    fn synced_dots(&self, bounds: Bounds<Pixels>, cx: &App) -> Vec<Point<Pixels>> {
        let hover = self.hover.borrow();
        if hover.active_chart.is_none() || hover.active_chart == Some(self.chart_id) {
            return Vec::new();
        }

        let position = point(px(hover.cursor_x), px(bounds.size.height.as_f32() / 2.));
        self.inner
            .tooltip_state(position, bounds, cx)
            .map(|state| state.dots)
            .unwrap_or_default()
    }
}

impl IntoElement for SyncedChart {
    type Element = PlotElement<Self>;

    fn into_element(self) -> Self::Element {
        PlotElement::new(self)
    }
}

impl Plot for SyncedChart {
    fn prepaint(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<AnyElement> {
        let mut children = self.inner.prepaint(bounds, window, cx);

        let color = self
            .data
            .colors
            .get(&self.signal_index)
            .copied()
            .unwrap_or(cx.theme().chart_1);

        for dot_position in self.synced_dots(bounds, cx) {
            let mut dot = Dot::new(dot_position)
                .size(px(6.))
                .stroke(cx.theme().background)
                .fill(color)
                .halo(px(12.))
                .into_any_element();
            dot.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
            children.push(dot);
        }

        children
    }

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let chart_id = self.chart_id;
        self.inner.paint(bounds, window, cx);

        if let Some(zoom) = self.zoom.clone() {
            window.on_mouse_event(
                move |event: &ScrollEvent, phase, window: &mut Window, cx: &mut App| {
                    if phase == DispatchPhase::Capture
                        && event.control
                        && bounds.contains(&event.position)
                    {
                        let anchor = ((event.position.x - bounds.left()) / bounds.size.width)
                            .clamp(0.0, 1.0);
                        window.prevent_default();
                        cx.stop_propagation();
                        zoom(anchor, event, window, cx);
                    }
                },
            );
        }

        if let Some(pan) = self.pan.clone() {
            let pan_state = self.pan_state.clone();
            window.on_mouse_event(
                move |event: &MouseDownEvent, phase, window: &mut Window, cx: &mut App| {
                    if phase == DispatchPhase::Capture
                        && event.button == MouseButton::Left
                        && bounds.contains(&event.position)
                    {
                        let mut state = pan_state.borrow_mut();
                        state.active_chart = Some(chart_id);
                        state.last_x = event.position.x.as_f32();
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                },
            );

            let pan_state = self.pan_state.clone();
            let pan = pan.clone();
            window.on_mouse_event(
                move |event: &MouseMoveEvent, phase, window: &mut Window, cx: &mut App| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }

                    let x = event.position.x.as_f32();
                    let delta = {
                        let mut state = pan_state.borrow_mut();
                        if state.active_chart != Some(chart_id) {
                            return;
                        }
                        let delta = x - state.last_x;
                        if delta.abs() < 1.0 {
                            return;
                        }
                        state.last_x = x;
                        delta
                    };

                    window.prevent_default();
                    cx.stop_propagation();
                    pan(delta / bounds.size.width.as_f32(), window, cx);
                },
            );

            let pan_state = self.pan_state.clone();
            window.on_mouse_event(
                move |event: &MouseUpEvent, phase, window: &mut Window, cx: &mut App| {
                    if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                        let mut state = pan_state.borrow_mut();
                        if state.active_chart == Some(chart_id) {
                            state.active_chart = None;
                            window.prevent_default();
                            cx.stop_propagation();
                        }
                    }
                },
            );
        }
    }

    fn id(&self) -> Option<ElementId> {
        self.inner.id()
    }

    fn accessibility_label(&self) -> Option<SharedString> {
        self.inner.accessibility_label()
    }

    fn interactive(&self) -> bool {
        self.inner.interactive()
    }

    fn appear(&mut self, appear: PlotAppear, window: &mut Window, cx: &mut App) {
        self.inner.appear(appear, window, cx);
    }

    fn appear_generation(&self) -> Option<u64> {
        self.inner.appear_generation()
    }

    fn tooltip_state(
        &self,
        position: Point<Pixels>,
        bounds: Bounds<Pixels>,
        cx: &App,
    ) -> Option<TooltipState> {
        self.inner.tooltip_state(position, bounds, cx)
    }

    fn hover(&mut self, hover: Option<&PlotHover>, window: &mut Window, cx: &mut App) {
        let next = match hover {
            Some(hover) if hover.is_hovered() => {
                let state = hover.state();
                self.data
                    .points
                    .get(&self.signal_index)
                    .and_then(|points| points.get(state.index))
                    .map(|point| {
                        (
                            Some(self.chart_id),
                            Some(point.timestamp_ns),
                            state.cross_line.x.as_f32(),
                        )
                    })
            }
            Some(_) | None => {
                let current = self.hover.borrow();
                (current.active_chart == Some(self.chart_id)).then_some((None, None, 0.))
            }
        };

        if let Some((active_chart, timestamp_ns, cursor_x)) = next {
            let mut state = self.hover.borrow_mut();
            if state.active_chart != active_chart
                || state.timestamp_ns != timestamp_ns
                || state.cursor_x != cursor_x
            {
                state.active_chart = active_chart;
                state.timestamp_ns = timestamp_ns;
                state.cursor_x = cursor_x;
            }
        }

        self.inner.hover(hover, window, cx);
    }

    fn tooltip(
        &self,
        state: &TooltipState,
        cursor: Point<Pixels>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let source = self.data.points.get(&self.signal_index)?.get(state.index)?;
        let is_line = matches!(&self.inner, ChartInner::Line(_));
        let source_color = self
            .data
            .colors
            .get(&self.signal_index)
            .copied()
            .unwrap_or(cx.theme().chart_1);

        let dots = state.dots.iter().copied().map(|position| {
            Dot::new(position)
                .size(px(6.))
                .stroke(cx.theme().background)
                .fill(source_color)
                .halo(px(12.))
        });

        let title = match &self.inner {
            ChartInner::Line(_) => source.time.clone(),
            ChartInner::Envelope(_) => format!("{} min", source.time),
            ChartInner::CandleRange(_, _) => format!("{} h", source.time),
        };

        let mut tooltip = Tooltip::new(cursor, bounds.size)
            .cross_line(CrossLine::new(state.cross_line))
            .dots(dots)
            .title(title);

        let mut order = Vec::with_capacity(self.order.len());
        order.push(self.signal_index);
        order.extend(
            self.order
                .iter()
                .copied()
                .filter(|index| *index != self.signal_index),
        );

        for index in order {
            let Some(points) = self.data.points.get(&index) else {
                continue;
            };
            let Some(point) = nearest_point(points, source.timestamp_ns) else {
                continue;
            };

            let color = self
                .data
                .colors
                .get(&index)
                .copied()
                .unwrap_or(cx.theme().chart_1);
            let label = self
                .data
                .labels
                .get(&index)
                .cloned()
                .unwrap_or_else(|| SharedString::from(format!("signal-{index}")));

            let value = if is_line {
                format!("{:.3}", point.value)
            } else {
                format!(
                    "{:.3} ~ {:.3} (avg {:.3})",
                    point.min, point.max, point.value
                )
            };
            tooltip = tooltip.row(color, label, value);
        }

        Some(tooltip.into_any_element())
    }
}

fn nearest_index(points: &[ChartPoint], timestamp_ns: u64) -> Option<usize> {
    if points.is_empty() {
        return None;
    }

    let index = points.partition_point(|point| point.timestamp_ns < timestamp_ns);
    match index {
        0 => Some(0),
        index if index >= points.len() => Some(points.len() - 1),
        index => {
            let previous = index - 1;
            let next = index;
            let previous_delta = timestamp_ns.abs_diff(points[previous].timestamp_ns);
            let next_delta = points[next].timestamp_ns.abs_diff(timestamp_ns);
            Some(if previous_delta <= next_delta {
                previous
            } else {
                next
            })
        }
    }
}

fn nearest_point(points: &[ChartPoint], timestamp_ns: u64) -> Option<&ChartPoint> {
    points.get(nearest_index(points, timestamp_ns)?)
}
