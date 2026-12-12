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
use crate::decode::{ChartMode, ChartPoint, SignalCatalog, scan_logs};
mod chart;
mod table;

use table::TableRow;

use crate::synced_chart::{HoverState, PanState};

const LEFT_PANEL_WIDTH: f32 = 360.;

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
            cx.new(|cx| InputState::new(window, cx).placeholder("搜索时间，例如 18:30"));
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
            .w(px(LEFT_PANEL_WIDTH))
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

    fn content(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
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
                .child(self.chart_area(window, cx))
                .into_any_element(),
            ViewKind::Table => self.table_area(cx),
        }
    }
}

impl Render for CanReadApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let left_panel = self.left_panel(cx);
        let tabs = self.tabs(cx);
        let content = self.content(window, cx);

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
