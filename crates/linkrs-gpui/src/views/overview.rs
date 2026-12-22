use gpui_kit::assets::IconName;
use gpui_kit::base::dock::PanelEvent;
use gpui_kit::base::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Sizable as _};
use gpui_kit::{
    div, px, App, Context, EventEmitter, Focusable, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Window,
};

use crate::components::{
    card, card_body, card_head, card_stack, kpi_grid, page_body, page_column, panel_header, Kpi,
};
use crate::i18n::t;
use crate::services::{connection_service, monitoring_service};
use crate::state::AppState;

/// Landing overview: four live KPI tiles and shortcut entries into the main
/// panels. Mirrors the web studio dashboard.
pub struct OverviewPanel {
    overview: serde_json::Value,
    system: serde_json::Value,
    database: serde_json::Value,
    queries: serde_json::Value,
    loading: bool,
    error: Option<SharedString>,
    focus_handle: gpui_kit::FocusHandle,
}

impl OverviewPanel {
    pub(crate) const PANEL_NAME: &'static str = "Overview";

    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        cx.observe(&state, |_, _, cx| cx.notify()).detach();
        let mut panel = Self {
            overview: serde_json::Value::Null,
            system: serde_json::Value::Null,
            database: serde_json::Value::Null,
            queries: serde_json::Value::Null,
            loading: false,
            error: None,
            focus_handle: cx.focus_handle(),
        };
        panel.refresh(cx);
        panel
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        cx.notify();
        let overview = monitoring_service::overview(cx);
        let system = monitoring_service::system(cx);
        let database = monitoring_service::database(cx);
        let queries = monitoring_service::query_stats(cx);
        cx.spawn(async move |this, cx| {
            let overview = overview.await;
            let system = system.await;
            let database = database.await;
            let queries = queries.await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match (overview, system, database, queries) {
                    (Ok(overview), Ok(system), Ok(database), Ok(queries)) => {
                        this.overview = overview;
                        this.system = system;
                        this.database = database;
                        this.queries = queries;
                        this.error = None;
                    }
                    (overview, _, _, _) => {
                        if let Err(error) = &overview {
                            if connection_service::is_session_expired(error) {
                                connection_service::invalidate_session(cx);
                            }
                            this.error = Some(error.to_string().into());
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn shortcut(
        &self,
        id: &'static str,
        label_key: &'static str,
        panel: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let label = t(label_key, crate::i18n::locale(cx));
        Button::new(id)
            .label(label)
            .ghost()
            .small()
            .on_click(cx.listener(move |_, _, _, cx| {
                AppState::global(cx).update(cx, |state, cx| state.request_panel(panel, cx));
            }))
    }

    fn number(&self, payload: &serde_json::Value, keys: &[&str]) -> Option<f64> {
        keys.iter()
            .find_map(|key| monitoring_service::number_at(payload, key))
    }
}

impl Focusable for OverviewPanel {
    fn focus_handle(&self, _cx: &App) -> gpui_kit::FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for OverviewPanel {}

impl gpui_kit::base::dock::Panel for OverviewPanel {
    fn panel_name(&self) -> &'static str {
        Self::PANEL_NAME
    }
}

impl gpui_kit::component::dock::Panel for OverviewPanel {
    fn tab_name(&self, cx: &App) -> Option<SharedString> {
        Some(t("nav.overview", crate::i18n::locale(cx)).into())
    }
}

impl Render for OverviewPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = crate::i18n::locale(cx);
        let dense = crate::settings::global(cx).density.is_dense();

        let vertices = self
            .number(&self.database, &["total_vertices", "vertices"])
            .or_else(|| self.number(&self.overview, &["total_vertices", "vertices"]));
        let storage = self
            .number(
                &self.database,
                &["storage.total_size_bytes", "total_size_bytes"],
            )
            .or_else(|| self.number(&self.overview, &["total_size_bytes"]));
        let qps = self
            .number(&self.database, &["performance.queries_per_second", "qps"])
            .or_else(|| self.number(&self.queries, &["qps"]));
        let searches = self
            .number(&self.queries, &["total_queries"])
            .or_else(|| self.number(&self.overview, &["total_queries"]));
        let empty = t("common.emptyValue", locale);
        let format_count = |value: Option<f64>| {
            value
                .map(|number| format!("{number:.0}"))
                .unwrap_or_else(|| empty.to_string())
        };
        let format_storage = |value: Option<f64>| match value {
            Some(bytes) if bytes >= 1024.0 * 1024.0 * 1024.0 => {
                format!("{:.2} GiB", bytes / (1024.0 * 1024.0 * 1024.0))
            }
            Some(bytes) if bytes >= 1024.0 * 1024.0 => {
                format!("{:.2} MiB", bytes / (1024.0 * 1024.0))
            }
            Some(bytes) if bytes >= 1024.0 => format!("{:.2} KiB", bytes / 1024.0),
            Some(bytes) => format!("{bytes:.0} B"),
            None => empty.to_string(),
        };
        let uptime = self
            .number(&self.system, &["uptime_secs", "uptime"])
            .map(|secs| format!("{:.1} h", secs / 3600.0))
            .unwrap_or_else(|| empty.to_string());
        let active = self
            .number(&self.database, &["active_queries"])
            .or_else(|| self.number(&self.queries, &["active_queries"]));

        let actions = h_flex()
            .items_center()
            .gap_2()
            .child(
                Button::new("overview-refresh")
                    .icon(IconName::RefreshCw)
                    .small()
                    .ghost()
                    .disabled(self.loading)
                    .accessibility_label(crate::i18n::t("common.refresh", crate::i18n::locale(cx)))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .into_any_element();

        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(panel_header(
                SharedString::from(t("nav.overview", locale)),
                Some(t("overview.subtitle", locale).into()),
                Some(actions),
                cx,
            ))
            .child(match self.error.clone() {
                Some(message) => div()
                    .px(px(20.))
                    .py(px(8.))
                    .child(
                        gpui_kit::component::alert::Alert::error("overview-error", message).small(),
                    )
                    .into_any_element(),
                None => div().into_any_element(),
            })
            .child(
                page_body("overview-body", cx).child(
                    page_column().child(
                        card_stack()
                            .child(kpi_grid(
                                vec![
                                    Kpi::new(
                                        t("overview.kpiVertices", locale),
                                        format_count(vertices),
                                    ),
                                    Kpi::new(
                                        t("overview.kpiStorage", locale),
                                        format_storage(storage),
                                    ),
                                    Kpi::new(
                                        t("overview.kpiQps", locale),
                                        qps.map(|value| format!("{value:.2}"))
                                            .unwrap_or_else(|| empty.to_string()),
                                    ),
                                    Kpi::new(
                                        t("overview.kpiQueries", locale),
                                        format_count(searches),
                                    ),
                                ],
                                cx,
                            ))
                            .child(
                                card(cx)
                                    .child(card_head(t("overview.shortcuts", locale), None, cx))
                                    .child(
                                        card_body(dense)
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .flex_wrap()
                                                    .gap_2()
                                                    .child(self.shortcut(
                                                        "overview-go-console",
                                                        "nav.console",
                                                        "Console",
                                                        cx,
                                                    ))
                                                    .child(self.shortcut(
                                                        "overview-go-data",
                                                        "nav.dataBrowser",
                                                        "DataBrowser",
                                                        cx,
                                                    ))
                                                    .child(self.shortcut(
                                                        "overview-go-graph",
                                                        "nav.graph",
                                                        "Graph",
                                                        cx,
                                                    ))
                                                    .child(self.shortcut(
                                                        "overview-go-monitoring",
                                                        "nav.monitoring",
                                                        "Monitoring",
                                                        cx,
                                                    ))
                                                    .child(self.shortcut(
                                                        "overview-go-schema",
                                                        "nav.schema",
                                                        "Schema",
                                                        cx,
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .mt(px(12.))
                                                    .text_size(px(12.))
                                                    .text_color(theme.muted_foreground)
                                                    .child(SharedString::from(format!(
                                                        "{}: {} · {}: {}",
                                                        t("overview.activeQueries", locale),
                                                        format_count(active),
                                                        t("overview.uptime", locale),
                                                        uptime,
                                                    ))),
                                            ),
                                    ),
                            ),
                    ),
                ),
            )
    }
}
