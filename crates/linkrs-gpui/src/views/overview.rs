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
    card, card_body, card_head, card_stack, kpi_grid, page_body, page_column, panel_header,
    skeleton_rows, Kpi,
};
use crate::format;
use crate::i18n::t;
use crate::services::monitoring_service;
use crate::state::AppState;
use linkrs_client::ClientError;

/// Auto-poll cadence for the overview tiles while the statistics stream is
/// unavailable.
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Landing overview: four live KPI tiles and shortcut entries into the main
/// panels. Mirrors the web studio dashboard.
pub struct OverviewPanel {
    overview: serde_json::Value,
    system: serde_json::Value,
    database: serde_json::Value,
    queries: serde_json::Value,
    loading: bool,
    /// Whether one snapshot has landed; the first paint shows skeleton rows
    /// until the initial request resolves.
    loaded: bool,
    /// Set while the statistics stream is delivering cross-subsystem
    /// snapshots, so polling only refreshes the query counters.
    stream_live: bool,
    /// Bumped when the panel is disposed so detached timer loops stop.
    generation: u64,
    error: Option<SharedString>,
    focus_handle: gpui_kit::FocusHandle,
}

impl OverviewPanel {
    pub(crate) const PANEL_NAME: &'static str = "Overview";

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        cx.observe(&state, |_, _, cx| cx.notify()).detach();
        let mut panel = Self {
            overview: serde_json::Value::Null,
            system: serde_json::Value::Null,
            database: serde_json::Value::Null,
            queries: serde_json::Value::Null,
            loading: false,
            loaded: false,
            stream_live: false,
            generation: 0,
            error: None,
            focus_handle: cx.focus_handle(),
        };
        panel.refresh(cx);
        panel.spawn_loop(cx);
        panel.spawn_stream(window, cx);
        panel
    }

    /// Poll the query counters while the live statistics stream supplies the
    /// cross-subsystem snapshot; full refreshes resume if the stream drops.
    fn spawn_loop(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let view = cx.entity().downgrade();
        cx.spawn(async move |_this, cx| loop {
            cx.background_executor().timer(POLL_INTERVAL).await;
            let alive = view
                .update(cx, |this, cx| {
                    if this.generation != generation {
                        return false;
                    }
                    this.refresh(cx);
                    true
                })
                .unwrap_or(false);
            if !alive {
                break;
            }
        })
        .detach();
    }

    /// Follow the server statistics stream so the overview KPI tiles stay in
    /// sync without waiting for the polling timer.
    fn spawn_stream(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut receiver) = monitoring_service::stream(cx) else {
            return;
        };
        let generation = self.generation;
        cx.spawn_in(window, async move |this, cx| {
            while let Some(snapshot) = receiver.recv().await {
                let alive = this
                    .update(cx, |this, cx| {
                        if this.generation != generation {
                            return false;
                        }
                        if let Some(database) = snapshot.get("database") {
                            this.database = database.clone();
                        }
                        if let Some(system) = snapshot.get("system") {
                            this.system = system.clone();
                        }
                        this.overview = snapshot;
                        this.stream_live = true;
                        this.loaded = true;
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
            _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.stream_live = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        cx.notify();
        let live = self.stream_live;
        let overview = if live {
            None
        } else {
            Some(monitoring_service::overview(cx))
        };
        let system = if live {
            None
        } else {
            Some(monitoring_service::system(cx))
        };
        let database = if live {
            None
        } else {
            Some(monitoring_service::database(cx))
        };
        let queries = monitoring_service::query_stats(cx);
        cx.spawn(async move |this, cx| {
            let overview = match overview {
                Some(task) => Some(task.await),
                None => None,
            };
            let system = match system {
                Some(task) => Some(task.await),
                None => None,
            };
            let database = match database {
                Some(task) => Some(task.await),
                None => None,
            };
            let queries = queries.await;
            this.update(cx, |this, cx| {
                this.loading = false;
                this.loaded = true;
                let mut failed: Option<String> = None;
                if let Some(overview) = overview {
                    match overview {
                        Ok(value) => this.overview = value,
                        Err(error) => note_failure(&mut failed, &error, cx),
                    }
                }
                if let Some(system) = system {
                    match system {
                        Ok(value) => this.system = value,
                        Err(error) => note_failure(&mut failed, &error, cx),
                    }
                }
                if let Some(database) = database {
                    match database {
                        Ok(value) => this.database = value,
                        Err(error) => note_failure(&mut failed, &error, cx),
                    }
                }
                match queries {
                    Ok(value) => this.queries = value,
                    Err(error) => note_failure(&mut failed, &error, cx),
                }
                this.error = failed.map(SharedString::from);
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
        let format_count = |value: Option<f64>| format::count(value, empty);
        let format_storage = |value: Option<f64>| format::bytes(value, empty);
        let uptime = format::uptime(
            self.number(&self.system, &["uptime_secs", "uptime"]),
            locale,
            empty,
        );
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
                    .tooltip(crate::i18n::t("common.refresh", crate::i18n::locale(cx)))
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
                    .px(px(crate::metrics::PAGE_PAD_X))
                    .py(px(8.))
                    .child(
                        gpui_kit::component::alert::Alert::error("overview-error", message).small(),
                    )
                    .into_any_element(),
                None => div().into_any_element(),
            })
            .child(
                page_body("overview-body", cx).child(if !self.loaded && self.loading {
                    page_column()
                        .child(
                            card(cx)
                                .child(card_head(t("nav.overview", locale), None, cx))
                                .child(skeleton_rows(6, cx)),
                        )
                        .into_any_element()
                } else {
                    page_column()
                        .child(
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
                                            format::number(qps, 2, empty),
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
                        )
                        .into_any_element()
                }),
            )
    }
}

fn note_failure(failed: &mut Option<String>, error: &ClientError, cx: &mut App) {
    if failed.is_none() && !matches!(error, ClientError::QueryCancelled) {
        *failed = Some(crate::error_report::inline_error(error, cx).to_string());
    }
}
