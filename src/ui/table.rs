use crate::time::{TimePrecision, format_timestamp, parse_display_timestamp};

use super::*;

pub(super) struct TableRow {
    timestamp_ns: u64,
    has_date: bool,
    values: Vec<Option<f64>>,
}

impl TableRow {
    fn time_text(&self) -> String {
        format_timestamp(self.timestamp_ns, self.has_date, TimePrecision::Millisecond)
    }
}

fn table_search_index(rows: &[TableRow], query: &str) -> Option<usize> {
    if query.is_empty() || rows.is_empty() {
        return None;
    }
    let exact =
        parse_display_timestamp(query, true).or_else(|| parse_display_timestamp(query, false));
    if let Some(timestamp_ns) = exact {
        return Some(
            rows.partition_point(|row| row.timestamp_ns < timestamp_ns)
                .min(rows.len() - 1),
        );
    }
    rows.iter().position(|row| row.time_text().contains(query))
}

impl CanReadApp {
    pub(super) fn table_source_index(&self) -> Option<usize> {
        let source_id = self
            .active_tab()
            .filter(|tab| tab.kind == ViewKind::Table)
            .and_then(|tab| tab.source_chart_id)?;
        self.tabs
            .iter()
            .position(|tab| tab.id == source_id && tab.kind == ViewKind::Chart)
    }

    pub(super) fn table_signal_indices(&self) -> Vec<usize> {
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

    pub(super) fn rebuild_table_rows(&mut self) {
        self.table_rows_dirty = false;
        self.table_rows.clear();

        let signals = self.table_signal_indices();
        let mut rows: BTreeMap<u64, (bool, Vec<Option<f64>>)> = BTreeMap::new();

        for (position, &signal_index) in signals.iter().enumerate() {
            let Some(points) = self.raw_cache.get(&signal_index) else {
                continue;
            };
            for point in points.iter() {
                let entry = rows
                    .entry(point.timestamp_ns)
                    .or_insert_with(|| (point.has_date, vec![None; signals.len()]));
                entry.1[position] = Some(point.value);
            }
        }

        self.table_rows = rows
            .into_iter()
            .map(|(timestamp_ns, (has_date, values))| TableRow {
                timestamp_ns,
                has_date,
                values,
            })
            .collect();
        self.table_rows_source_id = self.table_source_index().map(|index| self.tabs[index].id);
    }

    pub(super) fn scroll_table_to_search(&mut self, cx: &mut Context<Self>) {
        let query = self.table_search_input.read(cx).value().trim().to_string();
        let Some(index) = table_search_index(&self.table_rows, &query) else {
            return;
        };
        self.table_scroll_handle
            .scroll_to_item(index, ScrollStrategy::Center);
    }

    pub(super) fn table_area(&mut self, cx: &mut Context<Self>) -> AnyElement {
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
            .child(
                div()
                    .w(px(200.))
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .child("时间"),
            )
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
                                .w(px(200.))
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .child(row.time_text()),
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
}

#[cfg(test)]
mod tests {
    use super::{TableRow, table_search_index};
    use crate::time::parse_display_timestamp;

    fn row(time: &str) -> TableRow {
        TableRow {
            timestamp_ns: parse_display_timestamp(time, true).unwrap(),
            has_date: true,
            values: Vec::new(),
        }
    }

    #[test]
    fn partial_time_search_finds_matching_row() {
        let rows = [
            row("2026-12-03-18:29:59.000"),
            row("2026-12-03-18:30:01.000"),
        ];
        assert_eq!(table_search_index(&rows, "18:30"), Some(1));
        assert_eq!(table_search_index(&rows, "18:29"), Some(0));
    }
}
