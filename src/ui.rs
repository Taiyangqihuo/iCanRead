use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use can_dbc::Dbc;

use gpui_kit::base::{Disableable as _, VirtualListScrollHandle, v_virtual_list};
use gpui_kit::{
    component::{
        ActiveTheme, Icon, IconName, Sizable as _, WindowExt,
        button::{Button, ButtonCustomVariant, ButtonVariants as _},
        chart::{AreaChart, CandlestickChart, LineChart},
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputEvent, InputState},
        list::ListItem,
        notification::NotificationType,
        scroll::{ScrollableElement as _, Scrollbar, ScrollbarMode},
        spinner::Spinner,
        tab::{Tab, TabBar},
        tree::{TreeItem, TreeState, tree},
        v_flex,
    },
    *,
};

use crate::dbc::decode_dbc_text;
use crate::decode::{ChartMode, ChartPoint, ENVELOPE_THRESHOLD_NS, SignalCatalog, scan_logs};
use crate::synced_chart::{
    ChartData, ChartInner, HoverState, PanHandler, PanState, SyncedChart, ZoomHandler,
};

const MAX_DRAW_POINTS: usize = 2000;
const RAW_SWITCH_NS: u64 = 30 * 60 * 1_000_000_000;
const CANDLE_ENTER_NS: u64 = 48 * 60 * 60 * 1_000_000_000;
const CANDLE_EXIT_NS: u64 = 12 * 60 * 60 * 1_000_000_000;

#[derive(Clone, Copy)]
enum FileTarget {
    Dbc,
    Log,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewKind {
    Chart,
    Table,
}

#[derive(Clone, Copy)]
struct ObservedSignal {
    index: usize,
    visible: bool,
}

struct ViewTab {
    id: usize,
    title: String,
    kind: ViewKind,
    signals: Vec<ObservedSignal>,
    source_chart_id: Option<usize>,
    display_mode: ChartMode,
    view_start_ns: Option<u64>,
    view_end_ns: Option<u64>,
}

struct TableRow {
    timestamp_ns: u64,
    values: Vec<Option<f64>>,
}

struct CanReadApp {
    dbc_path: Option<PathBuf>,
    log_paths: Vec<PathBuf>,
    catalog: Option<SignalCatalog>,
    raw_cache: HashMap<usize, Rc<Vec<ChartPoint>>>,
    envelope_cache: HashMap<usize, Rc<Vec<ChartPoint>>>,
    hourly_cache: HashMap<usize, Rc<Vec<ChartPoint>>>,
    time_start_ns: Option<u64>,
    time_end_ns: Option<u64>,
    scanned_signals: BTreeSet<usize>,
    pending_signals: BTreeSet<usize>,
    data_generation: u64,
    is_decoding: bool,
    parsing_dbc: bool,
    show_help: bool,
    status: String,
    search_input: Entity<InputState>,
    tree_state: Entity<TreeState>,
    table_search_input: Entity<InputState>,
    table_scroll_handle: VirtualListScrollHandle,
    table_rows: Vec<TableRow>,
    table_rows_source_id: Option<usize>,
    table_rows_dirty: bool,
    hover_state: Rc<RefCell<HoverState>>,
    pan_state: Rc<RefCell<PanState>>,
    _search_subscription: Subscription,
    _table_search_subscription: Subscription,
    tabs: Vec<ViewTab>,
    active_tab: usize,
    next_view_id: usize,
    next_chart_index: usize,
}

impl CanReadApp {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("搜索信号..."));
        let table_search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("搜索时间，例如 123.456"));
        let tree_state = cx.new(|cx| TreeState::new(cx));
        let hover_state = Rc::new(RefCell::new(HoverState::default()));
        let pan_state = Rc::new(RefCell::new(PanState::default()));
        let search_subscription = cx.subscribe(&search_input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.rebuild_tree(cx);
            }
        });
        let table_search_subscription =
            cx.subscribe(&table_search_input, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.scroll_table_to_search(cx);
                }
            });
        Self {
            dbc_path: None,
            log_paths: Vec::new(),
            catalog: None,
            raw_cache: HashMap::new(),
            envelope_cache: HashMap::new(),
            hourly_cache: HashMap::new(),
            time_start_ns: None,
            time_end_ns: None,
            scanned_signals: BTreeSet::new(),
            pending_signals: BTreeSet::new(),
            data_generation: 0,
            is_decoding: false,
            parsing_dbc: false,
            show_help: false,
            status: "选择 DBC 和日志文件后点击解析".to_string(),
            search_input,
            tree_state,
            table_search_input,
            table_scroll_handle: VirtualListScrollHandle::new(),
            table_rows: Vec::new(),
            table_rows_source_id: None,
            table_rows_dirty: true,
            hover_state,
            pan_state,
            _search_subscription: search_subscription,
            _table_search_subscription: table_search_subscription,
            tabs: Vec::new(),
            active_tab: 0,
            next_view_id: 0,
            next_chart_index: 0,
        }
    }

    fn show_error(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
        message: impl Into<SharedString>,
    ) {
        window.push_notification((NotificationType::Error, message), cx);
    }

    fn pick_file(&mut self, target: FileTarget, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: matches!(target, FileTarget::Log),
            prompt: Some(
                match target {
                    FileTarget::Dbc => "选择 DBC 文件 (*.dbc)",
                    FileTarget::Log => "选择日志文件 (*.asc, *.trc, *.blf, *.gz, *.zip)",
                }
                .into(),
            ),
        });

        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let (paths, ignored) = filter_paths(target, paths);
            if paths.is_empty() {
                this.update_in(cx, |this, window, cx| {
                    let message = match target {
                        FileTarget::Dbc => "DBC 文件仅支持 .dbc",
                        FileTarget::Log => "日志文件仅支持 .asc / .trc / .blf / .gz / .zip",
                    };
                    this.show_error(window, cx, message);
                    cx.notify();
                })
                .ok();
                return;
            }

            this.update_in(cx, |this, _, cx| {
                match target {
                    FileTarget::Dbc => this.dbc_path = paths.into_iter().next(),
                    FileTarget::Log => this.log_paths = paths,
                }

                this.catalog = None;
                for tab in &mut this.tabs {
                    tab.signals.clear();
                }
                this.raw_cache.clear();
                this.envelope_cache.clear();
                this.hourly_cache.clear();
                this.time_start_ns = None;
                this.time_end_ns = None;
                this.scanned_signals.clear();
                this.pending_signals.clear();
                this.is_decoding = false;
                this.data_generation = this.data_generation.wrapping_add(1);
                *this.hover_state.borrow_mut() = HoverState::default();
                *this.pan_state.borrow_mut() = PanState::default();
                this.table_rows_dirty = true;
                this.rebuild_tree(cx);
                this.status = if ignored == 0 {
                    "文件已选择，点击“解析信号”".to_string()
                } else {
                    format!("已忽略 {ignored} 个不支持的文件")
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn parse_sources(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dbc_path) = &self.dbc_path else {
            self.show_error(window, cx, "请先选择 DBC 文件");
            return;
        };
        if self.log_paths.is_empty() {
            self.show_error(window, cx, "请先选择日志文件");
            return;
        }

        let dbc_path = dbc_path.clone();
        let generation = self.data_generation;
        self.parsing_dbc = true;
        self.status = "正在解析 DBC...".to_string();
        cx.notify();

        let task = cx
            .background_executor()
            .spawn(async move { load_catalog(&dbc_path) });

        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;

            this.update_in(cx, |this, window, cx| {
                this.parsing_dbc = false;
                if this.data_generation != generation {
                    return;
                }

                match result {
                    Ok(catalog) => {
                        let signal_count = catalog.signals.len();
                        let group_count = catalog.groups.len();
                        let log_name = logs_label(&this.log_paths);

                        this.catalog = Some(catalog);
                        for tab in &mut this.tabs {
                            tab.signals.clear();
                        }
                        this.raw_cache.clear();
                        this.envelope_cache.clear();
                        this.hourly_cache.clear();
                        this.time_start_ns = None;
                        this.time_end_ns = None;
                        this.scanned_signals.clear();
                        this.pending_signals.clear();
                        this.is_decoding = false;
                        this.data_generation = this.data_generation.wrapping_add(1);
                        *this.hover_state.borrow_mut() = HoverState::default();
                        *this.pan_state.borrow_mut() = PanState::default();
                        this.table_rows_dirty = true;
                        if !this.tabs.iter().any(|tab| tab.kind == ViewKind::Chart) {
                            this.new_view(ViewKind::Chart, window, cx);
                        }
                        this.rebuild_tree(cx);
                        this.status = format!(
                            "已解析 {signal_count} 个信号 / {group_count} 个报文，日志: {log_name}"
                        );
                    }
                    Err(err) => this.show_error(window, cx, err),
                }

                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn rebuild_tree(&mut self, cx: &mut Context<Self>) {
        let Some(catalog) = self.catalog.as_ref() else {
            self.tree_state
                .update(cx, |state, cx| state.set_items(Vec::new(), cx));
            return;
        };

        let query = self
            .search_input
            .read(cx)
            .value()
            .to_string()
            .to_ascii_lowercase();

        let mut roots = Vec::new();
        for (group_index, group) in catalog.groups.iter().enumerate() {
            let mut children = Vec::new();

            for &signal_index in &group.signal_indices {
                let signal = &catalog.signals[signal_index];
                if !query.is_empty() && !signal.name.to_ascii_lowercase().contains(&query) {
                    continue;
                }

                let label = if signal.unit.is_empty() {
                    signal.name.clone()
                } else {
                    format!("{} [{}]", signal.name, signal.unit)
                };

                children.push(TreeItem::new(format!("sig:{signal_index}"), label));
            }

            if children.is_empty() {
                continue;
            }

            roots.push(
                TreeItem::new(format!("msg:{group_index}"), group.message_name.clone())
                    .expanded(true)
                    .children(children),
            );
        }

        self.tree_state
            .update(cx, |state, cx| state.set_items(roots, cx));
    }

    fn active_tab(&self) -> Option<&ViewTab> {
        self.tabs.get(self.active_tab)
    }

    fn active_tab_mut(&mut self) -> Option<&mut ViewTab> {
        self.tabs.get_mut(self.active_tab)
    }

    fn visible_signal_indices(&self) -> Vec<usize> {
        let Some(index) = self.signal_source_index() else {
            return Vec::new();
        };
        self.tabs[index]
            .signals
            .iter()
            .filter(|signal| signal.visible)
            .map(|signal| signal.index)
            .collect()
    }

    fn signal_source_index(&self) -> Option<usize> {
        match self.active_tab()?.kind {
            ViewKind::Chart => Some(self.active_tab),
            ViewKind::Table => self.table_source_index(),
        }
    }

    fn set_signal_visible(&mut self, index: usize, visible: bool) {
        let Some(source_index) = self.signal_source_index() else {
            return;
        };
        let Some(tab) = self.tabs.get_mut(source_index) else {
            return;
        };

        if let Some(signal) = tab.signals.iter_mut().find(|signal| signal.index == index) {
            signal.visible = visible;
        } else if visible {
            tab.signals.push(ObservedSignal { index, visible });
            tab.view_start_ns = None;
            tab.view_end_ns = None;
        }
        self.table_rows_dirty = true;
    }

    fn remove_signal(&mut self, index: usize) {
        let Some(source_index) = self.signal_source_index() else {
            return;
        };
        let Some(tab) = self.tabs.get_mut(source_index) else {
            return;
        };
        tab.signals.retain(|signal| signal.index != index);
        tab.view_start_ns = None;
        tab.view_end_ns = None;
        self.table_rows_dirty = true;
    }

    fn move_signal(&mut self, index: usize, delta: isize) {
        let Some(source_index) = self.signal_source_index() else {
            return;
        };
        let Some(tab) = self.tabs.get_mut(source_index) else {
            return;
        };
        let Some(from) = tab.signals.iter().position(|signal| signal.index == index) else {
            return;
        };
        let to = from as isize + delta;
        if to < 0 || to >= tab.signals.len() as isize {
            return;
        }
        tab.signals.swap(from, to as usize);
        self.table_rows_dirty = true;
    }

    fn table_source_index(&self) -> Option<usize> {
        let source_id = self
            .active_tab()
            .filter(|tab| tab.kind == ViewKind::Table)
            .and_then(|tab| tab.source_chart_id)?;
        self.tabs
            .iter()
            .position(|tab| tab.id == source_id && tab.kind == ViewKind::Chart)
    }

    fn table_signal_indices(&self) -> Vec<usize> {
        let Some(index) = self.table_source_index() else {
            return Vec::new();
        };
        self.tabs[index]
            .signals
            .iter()
            .filter(|signal| signal.visible)
            .map(|signal| signal.index)
            .collect()
    }

    fn rebuild_table_rows(&mut self) {
        self.table_rows_dirty = false;
        self.table_rows.clear();

        let signals = self.table_signal_indices();
        let mut rows: BTreeMap<u64, Vec<Option<f64>>> = BTreeMap::new();

        for (position, &signal_index) in signals.iter().enumerate() {
            let Some(points) = self.raw_cache.get(&signal_index) else {
                continue;
            };
            for point in points.iter() {
                let entry = rows
                    .entry(point.timestamp_ns)
                    .or_insert_with(|| vec![None; signals.len()]);
                entry[position] = Some(point.value);
            }
        }

        self.table_rows = rows
            .into_iter()
            .map(|(timestamp_ns, values)| TableRow {
                timestamp_ns,
                values,
            })
            .collect();
        self.table_rows_source_id = self.table_source_index().map(|index| self.tabs[index].id);
    }

    fn scroll_table_to_search(&mut self, cx: &mut Context<Self>) {
        let Ok(seconds) = self
            .table_search_input
            .read(cx)
            .value()
            .trim()
            .parse::<f64>()
        else {
            return;
        };
        if self.table_rows.is_empty() {
            return;
        }

        let timestamp_ns = (seconds * 1_000_000_000.0).max(0.0) as u64;
        let index = self
            .table_rows
            .partition_point(|row| row.timestamp_ns < timestamp_ns)
            .min(self.table_rows.len() - 1);
        self.table_scroll_handle
            .scroll_to_item(index, ScrollStrategy::Center);
    }

    fn jump_chart_to(&mut self, timestamp_ns: u64, cx: &mut Context<Self>) {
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

    fn full_time_range(&self) -> Option<(u64, u64)> {
        match (self.time_start_ns, self.time_end_ns) {
            (Some(start), Some(end)) => Some((start, end)),
            _ => None,
        }
    }

    fn time_range(&self) -> Option<(u64, u64)> {
        let tab = self.active_tab()?;
        if let (Some(start), Some(end)) = (tab.view_start_ns, tab.view_end_ns) {
            return Some((start, end));
        }
        self.full_time_range()
    }

    fn update_chart_mode(&mut self) -> ChartMode {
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

    fn zoom_time_axis(&mut self, anchor: f32, event: &ScrollEvent) {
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

    fn pan_time_axis(&mut self, delta_ratio: f32) {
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

    fn start_decode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(catalog), false) = (&self.catalog, self.log_paths.is_empty()) else {
            return;
        };

        let visible = self.visible_signal_indices();
        if visible.is_empty() {
            self.is_decoding = !self.pending_signals.is_empty();
            self.status = if self.is_decoding {
                "正在扫描信号...".to_string()
            } else {
                "请勾选信号".to_string()
            };
            cx.notify();
            return;
        }

        let requested = visible
            .iter()
            .copied()
            .filter(|index| {
                !self.scanned_signals.contains(index) && !self.pending_signals.contains(index)
            })
            .collect::<Vec<_>>();

        if requested.is_empty() {
            self.is_decoding = !self.pending_signals.is_empty();
            self.status = if self.is_decoding {
                "正在扫描信号...".to_string()
            } else {
                "已加载全部已选信号".to_string()
            };
            cx.notify();
            return;
        }

        let generation = self.data_generation;
        let paths = self.log_paths.clone();
        let catalog = catalog.clone();
        let scan_list = requested.clone();

        for &index in &requested {
            self.pending_signals.insert(index);
        }
        self.is_decoding = true;
        self.status = format!("正在扫描新增的 {} 个信号...", requested.len());
        cx.notify();

        let task = cx.background_executor().spawn(async move {
            scan_logs(&paths, &catalog, &scan_list).map_err(|err| format!("{err:?}"))
        });

        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;

            this.update_in(cx, |this, window, cx| {
                if this.data_generation != generation {
                    return;
                }

                for index in &requested {
                    this.pending_signals.remove(index);
                }
                this.is_decoding = !this.pending_signals.is_empty();

                match result {
                    Ok(result) => {
                        this.time_start_ns = result.start_ns;
                        this.time_end_ns = result.end_ns;
                        for item in result.raw {
                            this.raw_cache
                                .insert(item.signal_index, Rc::new(item.points));
                        }
                        for item in result.envelope {
                            this.envelope_cache
                                .insert(item.signal_index, Rc::new(item.points));
                        }
                        for item in result.hourly {
                            this.hourly_cache
                                .insert(item.signal_index, Rc::new(item.points));
                        }
                        for index in requested {
                            this.scanned_signals.insert(index);
                        }
                        this.table_rows_dirty = true;
                        this.status = if this.is_decoding {
                            "正在扫描其他新增信号...".to_string()
                        } else {
                            "信号已加载".to_string()
                        };
                    }
                    Err(err) => {
                        this.show_error(window, cx, format!("日志解析失败: {err}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn new_view(&mut self, kind: ViewKind, window: &mut Window, cx: &mut Context<Self>) {
        let (title, source_chart_id) = match kind {
            ViewKind::Chart => {
                self.next_chart_index += 1;
                (format!("图线视图{}", self.next_chart_index), None)
            }
            ViewKind::Table => {
                let Some(chart_index) = self.signal_source_index() else {
                    self.show_error(window, cx, "请先创建图线视图");
                    return;
                };
                let chart_id = self.tabs[chart_index].id;
                if let Some(existing) = self.tabs.iter().position(|tab| {
                    tab.kind == ViewKind::Table && tab.source_chart_id == Some(chart_id)
                }) {
                    self.active_tab = existing;
                    self.status = "该图线视图已有关联表格".to_string();
                    return;
                }
                (
                    format!("{} · 表格", self.tabs[chart_index].title),
                    Some(chart_id),
                )
            }
        };

        self.next_view_id += 1;
        let id = self.next_view_id;
        self.tabs.push(ViewTab {
            id,
            title,
            kind,
            signals: Vec::new(),
            source_chart_id,
            display_mode: ChartMode::Raw,
            view_start_ns: None,
            view_end_ns: None,
        });
        self.active_tab = self.tabs.len() - 1;
        self.table_rows_dirty = true;
    }

    fn close_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }

        self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.active_tab = 0;
        } else if index < self.active_tab {
            self.active_tab -= 1;
        } else if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }
        self.table_rows_dirty = true;
    }

    fn help_overlay(&self, cx: &mut Context<Self>) -> AnyElement {
        let steps = [
            "1. 点击“读取 DBC”选择 DBC 文件。",
            "2. 点击“读取日志”，可多选 ASC / TRC / BLF / GZIP / ZIP。",
            "3. 点击“解析”，解析完成后会自动创建图线视图。",
            "4. 在信号树中勾选信号；观察区可调整顺序或删除信号。",
            "5. Ctrl + 鼠标滚轮缩放时间轴，拖拽图表平移。",
            "6. 每个图线视图可创建一个关联表格，信号与图线视图同步。",
        ];

        div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .bottom_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(cx.theme().background.opacity(0.8))
            .child(
                v_flex()
                    .w(px(560.))
                    .max_h(px(520.))
                    .p_4()
                    .gap_2()
                    .bg(cx.theme().background)
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded_lg()
                    .child(div().text_base().child("使用说明"))
                    .children(steps.map(|step| div().text_sm().child(step)))
                    .child(
                        Button::new("close-help")
                            .label("关闭")
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_help = false;
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }

    fn left_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let can_parse = self.dbc_path.is_some() && !self.log_paths.is_empty();

        v_flex()
            .w(px(360.))
            .flex_shrink_0()
            .h_full()
            .p_3()
            .gap_2()
            .bg(cx.theme().sidebar)
            .text_color(cx.theme().sidebar_foreground)
            .border_r_1()
            .border_color(cx.theme().sidebar_border)
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(div().text_base().child("iCanRead"))
                    .child(
                        Button::new("show-help")
                            .custom(
                                ButtonCustomVariant::new(cx)
                                    .color(cx.theme().accent)
                                    .foreground(cx.theme().accent_foreground)
                                    .hover(cx.theme().accent)
                                    .hover_foreground(cx.theme().accent_foreground)
                                    .active(cx.theme().accent),
                            )
                            .rounded(px(6.))
                            .w(px(26.))
                            .h(px(20.))
                            .bg(cx.theme().accent)
                            .text_color(cx.theme().accent_foreground)
                            .tooltip("使用说明")
                            .icon(IconName::Info)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_help = !this.show_help;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .w_full()
                    .items_center()
                    .child(
                        v_flex()
                            .gap_1()
                            .flex_1()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .w_full()
                                    .child(
                                        Button::new("pick-dbc")
                                            .small()
                                            .flex_1()
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .gap_1()
                                                    .pl_1()
                                                    .items_center()
                                                    .child(Icon::new(IconName::File))
                                                    .child("读取 DBC"),
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.pick_file(FileTarget::Dbc, window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("pick-log")
                                            .small()
                                            .flex_1()
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .gap_1()
                                                    .pl_1()
                                                    .items_center()
                                                    .child(Icon::new(IconName::FileText))
                                                    .child("读取日志"),
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.pick_file(FileTarget::Log, window, cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .w_full()
                                    .child(
                                        Button::new("new-chart")
                                            .small()
                                            .flex_1()
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .gap_1()
                                                    .pl_1()
                                                    .items_center()
                                                    .child(Icon::new(IconName::ChartPie))
                                                    .child("新建图线视图"),
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.new_view(ViewKind::Chart, window, cx);
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("new-table")
                                            .small()
                                            .flex_1()
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .gap_1()
                                                    .pl_1()
                                                    .items_center()
                                                    .child(Icon::new(IconName::LayoutDashboard))
                                                    .child("新建表格视图"),
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.new_view(ViewKind::Table, window, cx);
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        Button::new("parse-signals")
                            .tooltip("解析信号")
                            .primary()
                            .small()
                            .text_xs()
                            .w(px(56.))
                            .h(px(56.))
                            .mr(px(4.))
                            .disabled(!can_parse || self.parsing_dbc)
                            .child(
                                v_flex()
                                    .w_full()
                                    .h_full()
                                    .items_center()
                                    .justify_center()
                                    .gap_1()
                                    .child(if self.parsing_dbc {
                                        Spinner::new().into_any_element()
                                    } else {
                                        Icon::new(IconName::Play).into_any_element()
                                    })
                                    .child(
                                        v_flex()
                                            .items_center()
                                            .child(div().text_xs().child("解析")),
                                    ),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.parse_sources(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .truncate()
                    .child(self.status.clone()),
            )
            .child(div().text_xs().truncate().child(format!(
                "{} | {}",
                file_label(&self.dbc_path),
                logs_label(&self.log_paths)
            )))
            .child(Input::new(&self.search_input).w_full())
            .child(
                v_flex()
                    .flex_1()
                    .min_h(px(200.))
                    .child(self.signal_tree(cx)),
            )
            .child(self.observation_area(cx))
            .into_any_element()
    }

    fn observation_area(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(catalog) = self.catalog.as_ref() else {
            return div().into_any_element();
        };
        let Some(source_index) = self.signal_source_index() else {
            return div().into_any_element();
        };
        let signals = self.tabs[source_index].signals.clone();
        let mut rows = v_flex().gap_1();

        for (position, observed) in signals.iter().enumerate() {
            let index = observed.index;
            let Some(signal) = catalog.signals.get(index) else {
                continue;
            };
            let app = cx.weak_entity();
            let label = if signal.unit.is_empty() {
                signal.name.clone()
            } else {
                format!("{} [{}]", signal.name, signal.unit)
            };

            rows = rows.child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        Checkbox::new(("observed-check", index))
                            .checked(observed.visible)
                            .on_click(move |checked, window, cx| {
                                let Some(app) = app.upgrade() else {
                                    return;
                                };
                                app.update(cx, |this, cx| {
                                    this.set_signal_visible(index, *checked);
                                    this.start_decode(window, cx);
                                    cx.notify();
                                });
                            }),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .child(
                        Button::new(("observed-up", index))
                            .ghost()
                            .xsmall()
                            .icon(IconName::ArrowUp)
                            .disabled(position == 0)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.move_signal(index, -1);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(("observed-down", index))
                            .ghost()
                            .xsmall()
                            .icon(IconName::ArrowDown)
                            .disabled(position + 1 == signals.len())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.move_signal(index, 1);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(("observed-delete", index))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_signal(index);
                                cx.notify();
                            })),
                    ),
            );
        }

        let body = if signals.is_empty() {
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("暂无观察信号")
                .into_any_element()
        } else {
            rows.into_any_element()
        };

        v_flex()
            .h(px(260.))
            .flex_shrink_0()
            .pt_2()
            .gap_1()
            .border_t_1()
            .border_color(cx.theme().sidebar_border)
            .child(div().text_sm().child("信号观察区"))
            .child(div().flex_1().min_h_0().overflow_y_scrollbar().child(body))
            .into_any_element()
    }

    fn signal_tree(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(_) = self.catalog.as_ref() else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("解析后在这里选择信号"),
                )
                .into_any_element();
        };

        let app = cx.weak_entity();
        let tree_state = self.tree_state.clone();
        let visible_signals = self.visible_signal_indices();
        let tree_view = tree(&tree_state, move |ix, entry, selected, _, _cx| {
            let id = entry.item().id.as_ref();
            let signal_index = id
                .strip_prefix("sig:")
                .and_then(|value| value.parse::<usize>().ok());
            let checked = signal_index.is_some_and(|index| visible_signals.contains(&index));

            let mut row = h_flex().gap_2().items_center();
            if let Some(index) = signal_index {
                let app = app.clone();
                row = row.child(
                    Checkbox::new(("signal-check", index))
                        .checked(checked)
                        .on_click(move |checked, window, cx| {
                            let Some(app) = app.upgrade() else {
                                return;
                            };

                            app.update(cx, |this, cx| {
                                this.set_signal_visible(index, *checked);
                                this.start_decode(window, cx);
                                cx.notify();
                            });
                        }),
                );
            }

            ListItem::new(ix)
                .selected(selected)
                .h(px(26.))
                .child(row.child(entry.item().label.clone()))
        })
        .size_full();

        tree_view.into_any_element()
    }

    fn tabs(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let tabs = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let icon = match tab.kind {
                    ViewKind::Chart => IconName::ChartPie,
                    ViewKind::Table => IconName::Frame,
                };

                Tab::new()
                    .label(tab.title.clone())
                    .prefix(Icon::new(icon))
                    .suffix(
                        Button::new(("close-tab", tab.id))
                            .ghost()
                            .icon(IconName::Close)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.close_tab(index);
                                cx.notify();
                            })),
                    )
            })
            .collect::<Vec<_>>();

        TabBar::new("main-tabs")
            .underline()
            .selected_index(self.active_tab)
            .on_click(cx.listener(|this, index, _, cx| {
                this.active_tab = *index;
                *this.hover_state.borrow_mut() = HoverState::default();
                *this.pan_state.borrow_mut() = PanState::default();
                cx.notify();
            }))
            .children(tabs)
            .w_full()
    }

    fn table_area(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(source_index) = self.table_source_index() else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_color(cx.theme().muted_foreground)
                        .child("请先创建图线视图并勾选信号"),
                )
                .into_any_element();
        };

        let source_id = self.tabs[source_index].id;
        if self.table_rows_dirty || self.table_rows_source_id != Some(source_id) {
            self.rebuild_table_rows();
        }

        let signals = self.table_signal_indices();
        if signals.is_empty() || self.table_rows.is_empty() {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_color(cx.theme().muted_foreground)
                        .child("来源图线视图中没有可显示的数据"),
                )
                .into_any_element();
        }

        let catalog = self.catalog.as_ref();
        let source_title = self.tabs[source_index].title.clone();
        let row_count = self.table_rows.len();
        let item_sizes = Rc::new(vec![size(px(1.), px(28.)); row_count]);
        let scroll_handle = self.table_scroll_handle.clone();

        let header = h_flex()
            .h(px(28.))
            .w_full()
            .gap_2()
            .items_center()
            .child(div().w(px(110.)).child("时间"))
            .children(signals.iter().filter_map(|index| {
                let name = catalog
                    .and_then(|catalog| catalog.signals.get(*index))
                    .map(|signal| signal.name.clone())?;
                Some(div().flex_1().min_w_0().truncate().child(name))
            }));

        let list = v_virtual_list(
            cx.entity(),
            "table-virtual-list",
            item_sizes,
            move |this, range, _window, cx| {
                range
                    .map(|ix| {
                        let row = &this.table_rows[ix];
                        let mut cells = h_flex().w_full().gap_2().items_center().child(
                            div()
                                .w(px(110.))
                                .child(format!("{:.3}s", row.timestamp_ns as f64 / 1e9)),
                        );

                        for value in &row.values {
                            let text = value
                                .map(|value| format!("{value:.3}"))
                                .unwrap_or_else(|| "-".to_string());
                            cells = cells.child(div().flex_1().min_w_0().truncate().child(text));
                        }

                        let timestamp_ns = row.timestamp_ns;
                        div()
                            .id(("table-row", ix))
                            .h(px(28.))
                            .w_full()
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .hover(|style| style.bg(cx.theme().accent.opacity(0.12)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.jump_chart_to(timestamp_ns, cx);
                                cx.notify();
                            }))
                            .child(cells)
                    })
                    .collect()
            },
        )
        .track_scroll(&scroll_handle);

        v_flex()
            .size_full()
            .p_4()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Input::new(&self.table_search_input).w(px(220.)))
                    .child(
                        Button::new("table-search")
                            .label("搜索")
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.scroll_table_to_search(cx);
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("来源: {source_title} · {row_count} 行")),
                    ),
            )
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(list.size_full())
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .right_0()
                            .bottom_0()
                            .w(Scrollbar::width())
                            .child(
                                Scrollbar::vertical(&scroll_handle)
                                    .viewport_from_layout()
                                    .mode(ScrollbarMode::Always),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn chart_area(&mut self, cx: &mut Context<Self>) -> AnyElement {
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
                ChartMode::Raw => raw_render_points(slice),
                ChartMode::Envelope | ChartMode::Candle => slice.to_vec(),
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
            if event.control {
                if let Some(app) = app.upgrade() {
                    app.update(cx, |this, cx| {
                        this.zoom_time_axis(anchor, event);
                        cx.notify();
                    });
                }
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
            let title = match mode {
                ChartMode::Raw => format!("{} [{}] · 时间(s)", signal.name, signal.unit),
                ChartMode::Envelope => format!("{} [{}] · 时间(min)", signal.name, signal.unit),
                ChartMode::Candle => format!("{} [{}] · 时间(h)", signal.name, signal.unit),
            };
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
                        .y(|point: &ChartPoint| point.value)
                        .linear()
                        .x_tick_count(6)
                        .stroke(color)
                        .name(signal.name.clone()),
                ),
                ChartMode::Envelope => ChartInner::Envelope(
                    AreaChart::new(visible.as_ref().clone())
                        .id(("signal-chart", index))
                        .x(|point: &ChartPoint| point.time.clone())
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
                        .x_tick_count(6),
                ),
                ChartMode::Candle => {
                    let value_range = visible
                        .iter()
                        .map(|point| point.max - point.min)
                        .fold(0.0_f64, f64::max);
                    let eps = (value_range * 0.01).max(1e-6);

                    let range_chart = CandlestickChart::new(visible.as_ref().clone())
                        .id(("signal-chart", index))
                        .x(|point: &ChartPoint| point.time.clone())
                        .open(|point: &ChartPoint| point.min)
                        .high(|point: &ChartPoint| point.max)
                        .low(|point: &ChartPoint| point.min)
                        .close(|point: &ChartPoint| point.max)
                        .bullish(color.opacity(0.35))
                        .bearish(color.opacity(0.35))
                        .body_width_ratio(0.35)
                        .tick_margin(2);

                    let mean_chart = CandlestickChart::new(visible.as_ref().clone())
                        .id(("signal-mean", index))
                        .x(|point: &ChartPoint| point.time.clone())
                        .open(move |point: &ChartPoint| point.value - eps)
                        .high(move |point: &ChartPoint| point.value + eps)
                        .low(move |point: &ChartPoint| point.value - eps)
                        .close(move |point: &ChartPoint| point.value + eps)
                        .bullish(color)
                        .bearish(color)
                        .body_width_ratio(0.12)
                        .interactive(false);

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

    fn content(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(tab) = self.tabs.get(self.active_tab) else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    div()
                        .text_lg()
                        .text_color(cx.theme().muted_foreground)
                        .child("从左侧新建视图"),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("选择 DBC 和日志文件后，创建曲线或数据表视图"),
                )
                .into_any_element();
        };

        match tab.kind {
            ViewKind::Chart => v_flex()
                .size_full()
                .p_4()
                .child(self.chart_area(cx))
                .into_any_element(),
            ViewKind::Table => self.table_area(cx),
        }
    }
}

impl Render for CanReadApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let left_panel = self.left_panel(cx);
        let tabs = self.tabs(cx);
        let content = self.content(cx);

        let mut root = h_flex()
            .relative()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(left_panel)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(tabs)
                    .child(div().flex_1().min_h_0().child(content)),
            );

        if self.show_help {
            root = root.child(self.help_overlay(cx));
        }

        root
    }
}

fn load_catalog(path: &Path) -> Result<SignalCatalog, String> {
    let bytes = fs::read(path).map_err(|err| format!("读取 DBC 失败: {err}"))?;
    let text = decode_dbc_text(&bytes).map_err(|err| format!("DBC 编码失败: {err:?}"))?;
    let dbc = Dbc::try_from(text.as_str()).map_err(|err| format!("DBC 解析失败: {err}"))?;
    Ok(SignalCatalog::from_dbc(&dbc))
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

fn raw_render_points(points: &[ChartPoint]) -> Vec<ChartPoint> {
    if points.len() <= MAX_DRAW_POINTS {
        return points.iter().map(format_raw_point).collect();
    }

    let step = points.len().div_ceil(MAX_DRAW_POINTS);
    let mut result = Vec::with_capacity(MAX_DRAW_POINTS + 1);
    for index in (0..points.len()).step_by(step) {
        result.push(format_raw_point(&points[index]));
    }
    if let Some(last) = points.last() {
        if result
            .last()
            .is_none_or(|point| point.timestamp_ns != last.timestamp_ns)
        {
            result.push(format_raw_point(last));
        }
    }
    result
}

fn format_raw_point(point: &ChartPoint) -> ChartPoint {
    ChartPoint {
        timestamp_ns: point.timestamp_ns,
        time: format!("{:.3}s", point.timestamp_ns as f64 / 1_000_000_000.0),
        value: point.value,
        min: point.min,
        max: point.max,
        count: point.count,
    }
}

fn filter_paths(target: FileTarget, paths: Vec<PathBuf>) -> (Vec<PathBuf>, usize) {
    let extensions: &[&str] = match target {
        FileTarget::Dbc => &["dbc"],
        FileTarget::Log => &["asc", "trc", "blf", "gz", "zip"],
    };

    let mut kept = Vec::new();
    let mut ignored = 0usize;
    for path in paths {
        if has_extension(&path, extensions) {
            kept.push(path);
        } else {
            ignored += 1;
        }
    }

    if matches!(target, FileTarget::Dbc) {
        kept.truncate(1);
    }

    (kept, ignored)
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|ext| {
            extensions
                .iter()
                .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        })
}

fn logs_label(paths: &[PathBuf]) -> String {
    match paths {
        [] => "未选择".to_string(),
        [path] => file_label(&Some(path.clone())),
        _ => format!("{} 个文件", paths.len()),
    }
}

fn file_label(path: &Option<PathBuf>) -> String {
    path.as_ref()
        .and_then(|path| path.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("未选择")
        .to_string()
}

pub fn ui() {
    application().with_assets(assets::Assets).run(|cx| {
        init(cx);

        open_window(
            WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("iCanRead".into()),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    point(px(80.), px(48.)),
                    size(px(1180.), px(760.)),
                ))),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| CanReadApp::new(window, cx)),
        )
        .expect("Failed to open window");
    });
}
