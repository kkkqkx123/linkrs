use std::{cell::RefCell, rc::Rc};

use gpui_kit::assets::IconName;
use gpui_kit::base::Selectable as _;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    menu::PopupMenu,
    table::{Column, ColumnSort, TableDelegate, TableState},
    ActiveTheme as _, Sizable as _,
};
use gpui_kit::{
    actions, div, App, AppContext as _, Context, Entity, IntoElement, ParentElement as _,
    Styled as _, Window,
};
use linkrs_client::QueryResult;

use crate::components::empty_state;

actions!(linkrs, [CopyRow]);

/// Display-oriented snapshot of one result set: normalized cell strings plus
/// the active sort. Shared between the [`QueryTableDelegate`] and the owning
/// panel so the panel can swap data without rebuilding the table entity.
#[derive(Default)]
pub struct QueryTableData {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
    sort: Option<(usize, ColumnSort)>,
    /// Row highlighted by the last right click, consumed by copy actions.
    context_row: Option<usize>,
    /// Whether the table leads with a checkbox column for batch actions.
    selection_enabled: bool,
    /// Selected row indices in the current table order.
    selected: std::collections::BTreeSet<usize>,
}

impl QueryTableData {
    pub fn from_result(result: &QueryResult) -> Self {
        let columns = result.columns.clone();
        let rows = result
            .rows
            .iter()
            .map(|row| {
                columns
                    .iter()
                    .map(|name| format_value(row.get(name)))
                    .collect()
            })
            .collect();
        Self {
            columns,
            rows,
            ..Self::default()
        }
    }

    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Enable the leading checkbox column so callers can batch-process rows.
    pub fn with_selection(mut self) -> Self {
        self.selection_enabled = true;
        self
    }

    pub fn selected_rows(&self) -> Vec<usize> {
        self.selected.iter().copied().collect()
    }

    pub fn toggle_row(&mut self, row_ix: usize) {
        if !self.selected.remove(&row_ix) {
            self.selected.insert(row_ix);
        }
    }

    pub fn clear_selection(&mut self) {
        self.selected.clear();
    }

    /// Build a snapshot from pre-normalized columns and rows (used by the
    /// data browser, whose rows are flattened JSON rather than query output).
    pub fn from_columns_rows(columns: Vec<String>, rows: Vec<Vec<String>>) -> Self {
        Self {
            columns,
            rows,
            ..Self::default()
        }
    }

    /// Append one result page (cursor pagination) to the snapshot.
    pub fn extend_from_result(&mut self, result: &QueryResult) {
        if self.columns.is_empty() {
            self.columns.clone_from(&result.columns);
        }
        for row in &result.rows {
            self.rows.push(
                self.columns
                    .iter()
                    .map(|name| format_value(row.get(name)))
                    .collect(),
            );
        }
    }

    pub fn rows(&self) -> &[Vec<String>] {
        &self.rows
    }

    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// Rows joined for clipboard copy (tab-separated cells, newline rows).
    pub fn row_text(&self, row: usize) -> Option<String> {
        self.rows.get(row).map(|cells| cells.join("\t"))
    }

    /// Result snapshot as an array of objects for the JSON view.
    ///
    /// Cells keep their JSON shape when they parse (numbers, booleans,
    /// nested objects), `NULL` cells map to JSON `null`, and any other text
    /// stays a string, matching the console's JSON export behavior.
    pub fn to_json(&self) -> serde_json::Value {
        let items: Vec<serde_json::Value> = self
            .rows
            .iter()
            .map(|row| {
                let mut object = serde_json::Map::new();
                for (ix, name) in self.columns.iter().enumerate() {
                    let cell = row.get(ix).map(String::as_str).unwrap_or("NULL");
                    let value = if cell == "NULL" {
                        serde_json::Value::Null
                    } else {
                        serde_json::from_str(cell)
                            .unwrap_or_else(|_| serde_json::Value::String(cell.to_string()))
                    };
                    object.insert(name.clone(), value);
                }
                serde_json::Value::Object(object)
            })
            .collect();
        serde_json::Value::Array(items)
    }
}

/// Format one cell: JSON `null` renders as `NULL`, strings stay verbatim,
/// everything else is rendered through its JSON representation.
fn format_value(value: Option<&serde_json::Value>) -> String {
    match value {
        None | Some(serde_json::Value::Null) => "NULL".to_string(),
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// [`TableDelegate`] over a shared [`QueryTableData`] snapshot.
pub struct QueryTableDelegate {
    data: Rc<RefCell<QueryTableData>>,
}

impl QueryTableDelegate {
    pub fn new(data: Rc<RefCell<QueryTableData>>) -> Self {
        Self { data }
    }
}

impl TableDelegate for QueryTableDelegate {
    fn columns_count(&self, _cx: &App) -> usize {
        let data = self.data.borrow();
        data.columns.len() + usize::from(data.selection_enabled)
    }

    fn rows_count(&self, _cx: &App) -> usize {
        self.data.borrow().rows.len()
    }

    fn column(&self, col_ix: usize, _cx: &App) -> Column {
        let data = self.data.borrow();
        if data.selection_enabled && col_ix == 0 {
            return Column::new("", "__select__");
        }
        let index = if data.selection_enabled {
            col_ix - 1
        } else {
            col_ix
        };
        let name = data.columns.get(index).cloned().unwrap_or_default();
        Column::new(name.clone(), name).sortable()
    }

    fn perform_sort(
        &mut self,
        mut col_ix: usize,
        sort: ColumnSort,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let mut data = self.data.borrow_mut();
        if data.selection_enabled {
            if col_ix == 0 {
                return;
            }
            col_ix -= 1;
        }
        match sort {
            ColumnSort::Default => {
                data.sort = None;
            }
            ColumnSort::Ascending | ColumnSort::Descending => {
                let descending = sort == ColumnSort::Descending;
                let numeric = data.rows.iter().all(|cells| {
                    cells
                        .get(col_ix)
                        .and_then(|cell| cell.parse::<f64>().ok())
                        .is_some()
                });
                let key = |cells: &Vec<String>| cells.get(col_ix).cloned().unwrap_or_default();
                if numeric {
                    data.rows.sort_by(|a, b| {
                        let (a, b) = (key(a).parse::<f64>().ok(), key(b).parse::<f64>().ok());
                        a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal)
                    });
                } else {
                    data.rows.sort_by_key(|cells| key(cells));
                }
                if descending {
                    data.rows.reverse();
                }
                data.sort = Some((col_ix, sort));
            }
        }
        drop(data);
        cx.notify();
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let data = self.data.borrow();
        let selection_enabled = data.selection_enabled;
        if selection_enabled && col_ix == 0 {
            let selected = data.selected.contains(&row_ix);
            drop(data);
            let shared = self.data.clone();
            let table = cx.entity();
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Button::new(("table-select-row", row_ix))
                        .label(if selected { "✓" } else { "" })
                        .xsmall()
                        .ghost()
                        .selected(selected)
                        .on_click(move |_, _, cx| {
                            shared.borrow_mut().toggle_row(row_ix);
                            table.update(cx, |_, cx| cx.notify());
                        }),
                )
                .into_any_element();
        }
        let index = if selection_enabled {
            col_ix - 1
        } else {
            col_ix
        };
        let text = data
            .rows
            .get(row_ix)
            .and_then(|cells| cells.get(index))
            .cloned()
            .unwrap_or_default();
        let is_null = text == "NULL";
        drop(data);

        div()
            .size_full()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .text_color(if is_null {
                cx.theme().muted_foreground
            } else {
                cx.theme().foreground
            })
            .child(text)
            .into_any_element()
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _cx: &App) -> String {
        let data = self.data.borrow();
        if data.selection_enabled && col_ix == 0 {
            return String::new();
        }
        let index = if data.selection_enabled {
            col_ix - 1
        } else {
            col_ix
        };
        data.rows
            .get(row_ix)
            .and_then(|cells| cells.get(index))
            .cloned()
            .unwrap_or_default()
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: PopupMenu,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        self.data.borrow_mut().context_row = Some(row_ix);
        let label = crate::i18n::t("common.copyRow", crate::i18n::locale(cx));
        menu.menu(label, Box::new(CopyRow))
    }

    fn render_empty(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let locale = crate::i18n::locale(cx);
        empty_state(
            IconName::Inbox,
            crate::i18n::t("common.noRows", locale),
            Some(crate::i18n::t("console.emptyResultHint", locale).into()),
            cx,
        )
    }
}

/// Convenience constructor so panels always build tables with the shared-data
/// delegate.
pub fn new_table_state(
    data: &Rc<RefCell<QueryTableData>>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<TableState<QueryTableDelegate>> {
    cx.new(|cx| TableState::new(QueryTableDelegate::new(data.clone()), window, cx))
}

/// Copy the right-clicked row onto the clipboard.
pub fn on_copy_row(data: &Rc<RefCell<QueryTableData>>, cx: &mut App) {
    let text = data
        .borrow()
        .context_row
        .and_then(|row| data.borrow().row_text(row));
    if let Some(text) = text {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_json_keeps_cell_shapes() {
        let data = QueryTableData::from_columns_rows(
            vec!["id".into(), "name".into(), "meta".into()],
            vec![
                vec!["1".into(), "alice".into(), r#"{"ok":true}"#.into()],
                vec!["2".into(), "NULL".into(), "NULL".into()],
            ],
        );
        let json = data.to_json();
        let rows = json.as_array().expect("array of rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], serde_json::json!(1));
        assert_eq!(rows[0]["name"], serde_json::json!("alice"));
        assert_eq!(rows[0]["meta"], serde_json::json!({"ok": true}));
        assert_eq!(rows[1]["name"], serde_json::Value::Null);
    }
}
