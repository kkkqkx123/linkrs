use compograph_graph::GraphStore;
use compograph_host_gpui::{GraphHub, LayoutDriver};
use compograph_layout::{CircleLayout, CircleOptions};
use compograph_types::Point2;
use gpui_kit::assets::IconName;
use gpui_kit::base::dock::PanelEvent;
use gpui_kit::base::{Disableable as _, Selectable as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, Sizable as _, WindowExt as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, App, AppContext as _, ClickEvent, Context, Entity,
    EventEmitter, Focusable, InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, ParentElement as _, Render, ScrollDelta, ScrollEvent, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window,
};

use crate::components::{
    empty_state, panel_header, render_canvas_frame, render_graph_selection, skeleton_rows,
    GraphModel,
};
use crate::i18n::t;
use crate::services::graph_service;
use crate::services::graph_service::{GraphEdge, GraphNode};
use crate::state::AppState;

/// Upper bound for the search match list; the total is still reported.
const SEARCH_MATCH_LIMIT: usize = 50;

/// Graph explorer panel: seed-vid lookup, N-hop neighborhood expansion and
/// click-to-inspect, rendered natively by compograph (`components/graph_host`
/// owns the store/layout/camera session; this view only forwards frames and
/// gestures).
pub struct GraphPanel {
    seed: Entity<InputState>,
    search: Entity<InputState>,
    depth: usize,
    direction: String,
    model: GraphModel,
    degree: Option<(usize, usize, usize)>,
    loading: bool,
    message: Option<SharedString>,
    cursor_error: Option<SharedString>,
    /// Generation of the last console result import consumed; observed
    /// through the global state so sends from the console land on canvas.
    last_drop_generation: u64,
    /// Raw graph data before tag filter and simplification, kept so view
    /// controls and undo can rebuild the canvas.
    graph_nodes: Vec<GraphNode>,
    graph_edges: Vec<GraphEdge>,
    history: Vec<(Vec<GraphNode>, Vec<GraphEdge>)>,
    tag_filter: Option<String>,
    simplify: bool,
    scene_path: Entity<InputState>,
    focus_handle: gpui_kit::FocusHandle,
}

impl GraphPanel {
    pub(crate) const PANEL_NAME: &'static str = "Graph";

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let seed = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t("graph.seedPlaceholder", crate::i18n::locale(cx)))
        });
        let search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(t("graph.searchPlaceholder", crate::i18n::locale(cx)))
        });
        let store = cx.new(|_| GraphStore::new());
        let hub = cx.new(|_| GraphHub);
        let layout = cx.new(|cx| {
            LayoutDriver::new(
                cx,
                &store,
                &hub,
                Box::new(CircleLayout::with_options(CircleOptions::default())),
            )
        });
        let model = GraphModel::new(store, hub, layout, cx);
        let scene_path = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t("graph.scenePath", crate::i18n::locale(cx)))
        });
        scene_path.update(cx, |field, cx| {
            field.set_value("linkrs-graph.json", window, cx);
        });
        let state = AppState::global(cx);
        let last_drop_generation = state.read(cx).graph_generation;
        cx.observe(&state, |this, _, cx| this.consume_graph_drop(cx))
            .detach();
        Self {
            seed,
            search,
            depth: 1,
            direction: "BOTH".to_string(),
            model,
            degree: None,
            loading: false,
            message: None,
            cursor_error: None,
            last_drop_generation,
            graph_nodes: Vec::new(),
            graph_edges: Vec::new(),
            history: Vec::new(),
            tag_filter: None,
            simplify: false,
            scene_path,
            focus_handle: cx.focus_handle(),
        }
    }

    /// Replace the raw graph while keeping a bounded undo history.
    fn set_raw_graph(
        &mut self,
        nodes: Vec<GraphNode>,
        edges: Vec<GraphEdge>,
        remember: bool,
        cx: &mut Context<Self>,
    ) {
        if remember && (!self.graph_nodes.is_empty() || !self.graph_edges.is_empty()) {
            self.history
                .push((self.graph_nodes.clone(), self.graph_edges.clone()));
            if self.history.len() > 20 {
                self.history.remove(0);
            }
        }
        self.graph_nodes = nodes;
        self.graph_edges = edges;
        self.apply_view(cx);
    }

    /// Push the stored raw graph through the tag filter and simplification
    /// rules, then hand the visible subset to the canvas model.
    fn apply_view(&mut self, cx: &mut Context<Self>) {
        let mut nodes: Vec<GraphNode> = self
            .graph_nodes
            .iter()
            .filter(|node| match &self.tag_filter {
                Some(tag) => &node.tag == tag,
                None => true,
            })
            .cloned()
            .collect();
        let mut edges: Vec<GraphEdge> = self
            .graph_edges
            .iter()
            .filter(|edge| {
                nodes.iter().any(|node| node.vid == edge.src)
                    && nodes.iter().any(|node| node.vid == edge.dst)
            })
            .cloned()
            .collect();
        if self.simplify {
            let mut degree: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for edge in &edges {
                *degree.entry(edge.src.clone()).or_insert(0) += 1;
                *degree.entry(edge.dst.clone()).or_insert(0) += 1;
            }
            nodes.retain(|node| degree.get(&node.vid).copied().unwrap_or(0) >= 2);
            edges.retain(|edge| {
                nodes.iter().any(|node| node.vid == edge.src)
                    && nodes.iter().any(|node| node.vid == edge.dst)
            });
        }
        self.model.set_graph(&nodes, &edges, cx);
    }

    /// Restore the previous raw graph snapshot.
    fn undo_expand(&mut self, cx: &mut Context<Self>) {
        let Some((nodes, edges)) = self.history.pop() else {
            self.message = Some(t("graph.nothingToUndo", crate::i18n::locale(cx)).into());
            cx.notify();
            return;
        };
        self.graph_nodes = nodes;
        self.graph_edges = edges;
        self.apply_view(cx);
        self.message = None;
        cx.notify();
    }

    /// Tags present in the raw graph for the filter menu.
    fn graph_tags(&self) -> Vec<String> {
        let mut tags: Vec<String> = Vec::new();
        for node in &self.graph_nodes {
            if !node.tag.is_empty() && !tags.contains(&node.tag) {
                tags.push(node.tag.clone());
            }
        }
        tags.sort();
        tags
    }

    /// Serialize the raw graph model into the scene/export JSON shape.
    fn graph_json(&self) -> serde_json::Value {
        serde_json::json!({
            "nodes": self.graph_nodes.iter().map(|node| serde_json::json!({
                "vid": node.vid,
                "tag": node.tag,
                "properties": node.properties,
            })).collect::<Vec<_>>(),
            "edges": self.graph_edges.iter().map(|edge| serde_json::json!({
                "src": edge.src,
                "dst": edge.dst,
                "edge_type": edge.edge_type,
                "rank": edge.rank,
            })).collect::<Vec<_>>(),
        })
    }

    /// Write the current graph to the scene path and toast the result.
    fn export_json(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = crate::i18n::locale(cx);
        let path = self.scene_path.read(cx).value().trim().to_string();
        let path = if path.is_empty() {
            "linkrs-graph.json".to_string()
        } else {
            path
        };
        let payload = serde_json::to_string_pretty(&self.graph_json()).unwrap_or_default();
        match std::fs::write(&path, payload) {
            Ok(()) => window.push_notification(
                Notification::success(crate::i18n::tf("graph.exported", locale, &path)),
                cx,
            ),
            Err(error) => crate::error_report::report_plain_error(
                &error.to_string(),
                t("graph.exportJson", locale),
                window,
                cx,
            ),
        }
    }

    /// Render the current canvas to a PNG next to the scene path and toast
    /// the result.
    fn export_png(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = crate::i18n::locale(cx);
        let raw = self.scene_path.read(cx).value().trim().to_string();
        let path = if raw.is_empty() {
            "linkrs-graph.png".to_string()
        } else if let Some(stem) = raw.strip_suffix(".json") {
            format!("{stem}.png")
        } else if raw.ends_with(".png") {
            raw
        } else {
            format!("{raw}.png")
        };
        let Some(bytes) = self.model.export_png_bytes(cx) else {
            self.message = Some(t("common.noGraphData", locale).into());
            cx.notify();
            return;
        };
        match std::fs::write(&path, bytes) {
            Ok(()) => window.push_notification(
                Notification::success(crate::i18n::tf("graph.exported", locale, &path)),
                cx,
            ),
            Err(error) => crate::error_report::report_plain_error(
                &error.to_string(),
                t("graph.exportPng", locale),
                window,
                cx,
            ),
        }
    }

    /// Load a previously exported scene file into the canvas.
    fn load_scene(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = crate::i18n::locale(cx);
        let path = self.scene_path.read(cx).value().trim().to_string();
        let path = if path.is_empty() {
            "linkrs-graph.json".to_string()
        } else {
            path
        };
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) => {
                crate::error_report::report_plain_error(
                    &error.to_string(),
                    t("graph.loadScene", locale),
                    window,
                    cx,
                );
                return;
            }
        };
        let parsed: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(value) => value,
            Err(error) => {
                crate::error_report::report_plain_error(
                    &error.to_string(),
                    t("graph.loadScene", locale),
                    window,
                    cx,
                );
                return;
            }
        };
        let nodes: Vec<GraphNode> = parsed
            .get("nodes")
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(GraphNode {
                            vid: item.get("vid")?.as_str()?.to_string(),
                            tag: item
                                .get("tag")
                                .and_then(|value| value.as_str())
                                .unwrap_or("")
                                .to_string(),
                            properties: item
                                .get("properties")
                                .cloned()
                                .unwrap_or(serde_json::Value::Null),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let edges: Vec<GraphEdge> = parsed
            .get("edges")
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(GraphEdge {
                            src: item.get("src")?.as_str()?.to_string(),
                            dst: item.get("dst")?.as_str()?.to_string(),
                            edge_type: item
                                .get("edge_type")
                                .and_then(|value| value.as_str())
                                .unwrap_or("")
                                .to_string(),
                            rank: item
                                .get("rank")
                                .and_then(|value| value.as_i64())
                                .unwrap_or(0),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.tag_filter = None;
        self.simplify = false;
        self.set_raw_graph(nodes, edges, true, cx);
        self.message = None;
        window.push_notification(Notification::success(t("graph.sceneLoaded", locale)), cx);
        cx.notify();
    }

    /// Consume a console result import published after panel creation and
    /// replace the canvas content; stale generations stay untouched.
    fn consume_graph_drop(&mut self, cx: &mut Context<Self>) {
        let drop = {
            let state = AppState::global(cx).read(cx);
            if state.graph_generation == self.last_drop_generation {
                return;
            }
            state.graph_drop.clone()
        };
        if let Some((generation, neighborhood)) = drop {
            self.last_drop_generation = generation;
            self.set_raw_graph(neighborhood.nodes, neighborhood.edges, true, cx);
            self.degree = None;
            self.message = None;
            cx.notify();
        }
    }

    fn seed_text(&self, cx: &App) -> String {
        self.seed.read(cx).value().to_string()
    }

    /// Expand the neighborhood of the seed input up to `depth` hops.
    fn expand(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        let seed = self.seed_text(cx).trim().to_string();
        if seed.is_empty() {
            self.message =
                Some(crate::i18n::t("graph.enterSeedError", crate::i18n::locale(cx)).into());
            cx.notify();
            return;
        }
        if AppState::global(cx).read(cx).space.is_none() {
            self.message =
                Some(crate::i18n::t("graph.selectSpaceError", crate::i18n::locale(cx)).into());
            cx.notify();
            return;
        }
        self.loading = true;
        self.message = None;
        self.cursor_error = None;
        self.degree = None;
        cx.notify();

        let depth = self.depth;
        let direction = self.direction.clone();
        let task = graph_service::expand_neighborhood(cx, &seed, depth, &direction, None);
        let degree_task = graph_service::degree(cx, &seed);

        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let degree = degree_task.await.ok();
            this.update(cx, |this, cx| {
                this.loading = false;
                match outcome {
                    Ok(neighborhood) => {
                        this.set_raw_graph(neighborhood.nodes, neighborhood.edges, true, cx);
                        this.degree = degree;
                        if this.model.is_empty() {
                            this.message = Some(
                                crate::i18n::t("graph.noNeighbors", crate::i18n::locale(cx)).into(),
                            );
                        }
                    }
                    Err(error) => {
                        crate::error_report::set_inline_error(&mut this.message, &error, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Select a node from the list (or the seed locator): highlight it in
    /// the canvas and fetch its full vertex record for the property pane.
    fn locate(&mut self, vid: String, window: &mut Window, cx: &mut Context<Self>) {
        self.seed.update(cx, |field, cx| {
            field.set_value(vid.clone(), window, cx);
        });
        self.model.select_vid(Some(vid.clone()));
        let task = graph_service::vertex_detail(cx, &vid);
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            this.update(cx, |this, cx| {
                if let Ok(detail) = outcome {
                    let properties = detail
                        .get("vertex")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    let properties = properties.get("properties").cloned().unwrap_or(properties);
                    this.model.update_properties(&vid, properties);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Nodes matching the search query, capped for the match list.
    /// Matching mirrors the web studio predicate: vid or tag contains the
    /// query, case-insensitively. An empty query disables filtering.
    fn search_matches(&self, cx: &App) -> Option<(usize, Vec<(String, String)>)> {
        let query = self.search.read(cx).value().trim().to_lowercase();
        if query.is_empty() {
            return None;
        }
        let mut total = 0;
        let mut items = Vec::new();
        for (vid, label) in self.model.node_list() {
            if vid.to_lowercase().contains(&query) || label.to_lowercase().contains(&query) {
                total += 1;
                if items.len() < SEARCH_MATCH_LIMIT {
                    items.push((vid, label));
                }
            }
        }
        Some((total, items))
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let depth = self.depth;
        let direction = self.direction.clone();
        let layout_name = self.model.layout_name();
        h_flex()
            .flex_shrink_0()
            .flex_wrap()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(div().flex_1().min_w_0().child(Input::new(&self.seed)))
            .children([1usize, 2, 3].into_iter().map(|candidate| {
                Button::new(format!("graph-depth-{candidate}"))
                    .label(crate::i18n::tf(
                        "graph.hopCount",
                        crate::i18n::locale(cx),
                        candidate,
                    ))
                    .xsmall()
                    .selected(depth == candidate)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.depth = candidate;
                        cx.notify();
                    }))
            }))
            .children(["OUT", "IN", "BOTH"].into_iter().map(|candidate| {
                let active = direction == candidate;
                Button::new(format!("graph-direction-{candidate}"))
                    .label(candidate)
                    .xsmall()
                    .ghost()
                    .selected(active)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.direction = candidate.to_string();
                        cx.notify();
                    }))
            }))
            .children(
                GraphModel::layout_choices()
                    .iter()
                    .map(|(name, label_key)| {
                        let active = layout_name == *name;
                        let label = crate::i18n::t(label_key, crate::i18n::locale(cx));
                        Button::new(format!("graph-layout-{name}"))
                            .label(label)
                            .xsmall()
                            .ghost()
                            .selected(active)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.model.set_layout(name, cx);
                                cx.notify();
                            }))
                    }),
            )
            .child(
                Button::new("graph-expand")
                    .label(crate::i18n::t("graph.expand", crate::i18n::locale(cx)))
                    .icon(IconName::Network)
                    .primary()
                    .xsmall()
                    .disabled(self.loading)
                    .on_click(cx.listener(Self::expand)),
            )
            .child(
                Button::new("graph-undo")
                    .icon(IconName::RotateCcw)
                    .xsmall()
                    .ghost()
                    .disabled(self.history.is_empty())
                    .accessibility_label(t("graph.undo", crate::i18n::locale(cx)))
                    .tooltip(t("graph.undo", crate::i18n::locale(cx)))
                    .on_click(cx.listener(|this, _, _, cx| this.undo_expand(cx))),
            )
            .child(
                Button::new("graph-simplify")
                    .label(crate::i18n::t("graph.simplify", crate::i18n::locale(cx)))
                    .xsmall()
                    .ghost()
                    .selected(self.simplify)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.simplify = !this.simplify;
                        this.apply_view(cx);
                        cx.notify();
                    })),
            )
            .child({
                let view = cx.entity();
                let current = self.tag_filter.clone();
                let label = current.clone().unwrap_or_else(|| {
                    crate::i18n::t("graph.allTags", crate::i18n::locale(cx)).to_string()
                });
                let tags = self.graph_tags();
                let all_label =
                    crate::i18n::t("graph.allTags", crate::i18n::locale(cx)).to_string();
                Button::new("graph-tag-filter")
                    .label(label)
                    .icon(IconName::Tags)
                    .xsmall()
                    .ghost()
                    .dropdown_menu(move |menu, _, _| {
                        let all_view = view.clone();
                        let menu = menu.item(
                            PopupMenuItem::new(all_label.clone())
                                .checked(current.is_none())
                                .on_click(move |_, _, cx| {
                                    all_view.update(cx, |this, cx| {
                                        this.tag_filter = None;
                                        this.apply_view(cx);
                                        cx.notify();
                                    });
                                }),
                        );
                        tags.iter().fold(menu, |menu, tag| {
                            let tag_view = view.clone();
                            let tag_name = tag.clone();
                            menu.item(
                                PopupMenuItem::new(tag.clone())
                                    .checked(current.as_deref() == Some(tag.as_str()))
                                    .on_click(move |_, _, cx| {
                                        let tag_name = tag_name.clone();
                                        tag_view.update(cx, |this, cx| {
                                            this.tag_filter = Some(tag_name);
                                            this.apply_view(cx);
                                            cx.notify();
                                        });
                                    }),
                            )
                        })
                    })
            })
            .child(
                Button::new("graph-export")
                    .icon(IconName::Download)
                    .xsmall()
                    .ghost()
                    .accessibility_label(t("graph.exportJson", crate::i18n::locale(cx)))
                    .tooltip(t("graph.exportJson", crate::i18n::locale(cx)))
                    .on_click(cx.listener(|this, _, window, cx| this.export_json(window, cx))),
            )
            .child(
                Button::new("graph-export-png")
                    .icon(IconName::Image)
                    .xsmall()
                    .ghost()
                    .disabled(self.model.is_empty())
                    .accessibility_label(t("graph.exportPng", crate::i18n::locale(cx)))
                    .tooltip(t("graph.exportPng", crate::i18n::locale(cx)))
                    .on_click(cx.listener(|this, _, window, cx| this.export_png(window, cx))),
            )
            .child(
                Button::new("graph-load")
                    .icon(IconName::FolderOpen)
                    .xsmall()
                    .ghost()
                    .accessibility_label(t("graph.loadScene", crate::i18n::locale(cx)))
                    .tooltip(t("graph.loadScene", crate::i18n::locale(cx)))
                    .on_click(cx.listener(|this, _, window, cx| this.load_scene(window, cx))),
            )
    }

    fn render_stats(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let nodes = self.model.node_count();
        let edges = self.model.edge_count();
        let locale = crate::i18n::locale(cx);
        let degree = self
            .degree
            .map(|(out, inn, both)| {
                crate::i18n::tf_args("graph.degreeStats", locale, &[&out, &inn, &both])
            })
            .unwrap_or_else(|| crate::i18n::t("graph.degreeUnknown", locale).to_string());
        h_flex()
            .flex_shrink_0()
            .items_center()
            .gap_3()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(format!(
                        "{} · {degree}",
                        crate::i18n::tf_args("graph.nodeEdgeSummary", locale, &[&nodes, &edges])
                    ))),
            )
            .child(div().w(px(160.)).child(Input::new(&self.search)))
            .child(div().w(px(180.)).child(Input::new(&self.scene_path)))
            .child(div().flex_1())
            .child(
                Button::new("graph-zoom-in")
                    .label("+")
                    .xsmall()
                    .ghost()
                    .accessibility_label(crate::i18n::t("common.zoomIn", crate::i18n::locale(cx)))
                    .tooltip(crate::i18n::t("common.zoomIn", crate::i18n::locale(cx)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model.zoom_step(1.25);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("graph-zoom-out")
                    .label("−")
                    .xsmall()
                    .ghost()
                    .accessibility_label(crate::i18n::t("common.zoomOut", crate::i18n::locale(cx)))
                    .tooltip(crate::i18n::t("common.zoomOut", crate::i18n::locale(cx)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model.zoom_step(0.8);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("graph-reset")
                    .label(crate::i18n::t("graph.fit", crate::i18n::locale(cx)))
                    .xsmall()
                    .ghost()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model.fit_camera(cx);
                        cx.notify();
                    })),
            )
    }

    /// Native compograph canvas with point-select, drag and wheel zoom.
    fn render_canvas(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let size = window.viewport_size();
        self.model
            .set_viewport(f32::from(size.width), f32::from(size.height));
        let plans = self.model.plans(cx);
        let tokens = crate::components::graph_tokens(cx);
        let canvas = render_canvas_frame(plans, self.model.images(), &tokens);

        div()
            .id("graph-canvas")
            .flex_1()
            .min_h(px(280.))
            .relative()
            .overflow_hidden()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().muted.opacity(0.12))
            .child(canvas)
            .child(
                div()
                    .absolute()
                    .left(px(12.))
                    .bottom(px(12.))
                    .max_w(px(220.))
                    .px_2()
                    .py_1()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().popover.opacity(0.92))
                    .children(
                        self.model
                            .tag_legend()
                            .into_iter()
                            .map(|(label, color)| {
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .py(px(1.))
                                    .child(
                                        div().size(px(8.)).rounded_full().bg(gpui_kit::rgb(color)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(cx.theme().muted_foreground)
                                            .child(SharedString::from(label)),
                                    )
                            })
                            .chain(self.model.edge_type_legend().into_iter().map(
                                |(label, color, count)| {
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .py(px(1.))
                                        .child(
                                            div()
                                                .w(px(14.))
                                                .h(px(2.))
                                                .rounded_full()
                                                .bg(gpui_kit::rgb(color)),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(cx.theme().muted_foreground)
                                                .child(SharedString::from(format!(
                                                    "{label} ({count})"
                                                ))),
                                        )
                                },
                            )),
                    ),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                    let world = this.model.to_world(viewport_point(event.position));
                    let additive = event.modifiers.shift;
                    if this.model.press(world, additive, cx) {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, cx| {
                if this.model.drag_active() {
                    let world = this.model.to_world(viewport_point(event.position));
                    this.model.drag_to(world, cx);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.model.end_drag() {
                        cx.notify();
                    }
                }),
            )
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _window, cx| {
                let anchor = viewport_point(event.position);
                let lines = match &event.delta {
                    ScrollDelta::Pixels(pixels) => f32::from(pixels.y) / 16.0,
                    ScrollDelta::Lines(lines) => lines.y,
                };
                this.model.zoom_at(anchor, GraphModel::zoom_factor(lines));
                cx.notify();
            }))
    }
}

impl Focusable for GraphPanel {
    fn focus_handle(&self, _cx: &App) -> gpui_kit::FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for GraphPanel {}

impl gpui_kit::base::dock::Panel for GraphPanel {
    fn panel_name(&self) -> &'static str {
        Self::PANEL_NAME
    }
}

impl gpui_kit::component::dock::Panel for GraphPanel {
    fn tab_name(&self, cx: &App) -> Option<SharedString> {
        Some(crate::i18n::t("nav.graph", crate::i18n::locale(cx)).into())
    }
}

impl Render for GraphPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let view = cx.entity();
        let empty = self.model.is_empty();
        let selected = self.model.selected_detail();
        let (detail_title, detail_value) = match selected {
            Some((vid, label, detail)) => (format!("{vid} · {label}"), detail),
            None => (
                t("graph.noSelection", crate::i18n::locale(cx)).to_string(),
                serde_json::Value::Null,
            ),
        };
        let search_result = self.search_matches(cx);
        let search_count = search_result.as_ref().map(|(total, _)| *total);
        let search_nodes: Vec<(String, String)> = match search_result {
            Some((_, items)) => items,
            None => self.model.node_list(),
        };
        let nodes_title = match search_count {
            Some(total) => crate::i18n::tf("graph.matchCount", crate::i18n::locale(cx), total),
            None => crate::i18n::t("graph.nodes", crate::i18n::locale(cx)).to_string(),
        };

        v_flex()
            .id("graph-panel")
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(panel_header(
                SharedString::from(crate::i18n::t("nav.graph", crate::i18n::locale(cx))),
                Some(SharedString::from(crate::i18n::tf_args(
                    "graph.nodeEdgeSummary",
                    crate::i18n::locale(cx),
                    &[
                        &self.model.node_count() as &dyn std::fmt::Display,
                        &self.model.edge_count() as &dyn std::fmt::Display,
                    ],
                ))),
                None,
                cx,
            ))
            .child(self.render_toolbar(cx))
            .child(self.render_stats(cx))
            .when_some(self.message.clone(), |panel, message| {
                panel.child(div().px(px(20.)).py(px(8.)).child(
                    gpui_kit::component::alert::Alert::error("graph-error", message).small(),
                ))
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .p_2()
                            .gap_2()
                            .when(empty && self.loading, |panel| {
                                panel.child(skeleton_rows(4, cx))
                            })
                            .when(empty && !self.loading, |panel| {
                                panel.child(empty_state(
                                    IconName::Network,
                                    crate::i18n::t("graph.emptyTitle", crate::i18n::locale(cx)),
                                    Some(
                                        crate::i18n::t("graph.emptyHint", crate::i18n::locale(cx))
                                            .into(),
                                    ),
                                    cx,
                                ))
                            })
                            .when(!empty, |panel| {
                                panel.child(self.render_canvas(window, cx)).child(
                                    v_flex()
                                        .flex_shrink_0()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(SharedString::from(nodes_title)),
                                        )
                                        .child(
                                            div()
                                                .id("graph-nodes")
                                                .max_h(px(120.))
                                                .overflow_y_scroll()
                                                .children(search_nodes.into_iter().map(
                                                    |(vid, label)| {
                                                        let view = view.clone();
                                                        let select_vid = vid.clone();
                                                        let selected =
                                                            self.model.selected.as_deref()
                                                                == Some(vid.as_str());
                                                        view.update(cx, |_, cx| {
                                                            ListItem::new(format!(
                                                                "graph-node-{vid}"
                                                            ))
                                                            .selected(selected)
                                                            .child(
                                                                h_flex()
                                                                    .gap_2()
                                                                    .items_center()
                                                                    .min_w_0()
                                                                    .child(Icon::new(
                                                                        IconName::Database,
                                                                    ))
                                                                    .child(
                                                                        div()
                                                                            .text_sm()
                                                                            .min_w_0()
                                                                            .overflow_hidden()
                                                                            .whitespace_nowrap()
                                                                            .text_ellipsis()
                                                                            .child(label),
                                                                    ),
                                                            )
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.locate(
                                                                        select_vid.clone(),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                        })
                                                    },
                                                )),
                                        ),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("graph-detail")
                            .w(px(300.))
                            .flex_shrink_0()
                            .border_l_1()
                            .border_color(theme.border)
                            .overflow_y_scroll()
                            .child(render_graph_selection(
                                Some(detail_title.as_str()),
                                &detail_value,
                                cx,
                            ))
                            .child(
                                v_flex()
                                    .gap_1()
                                    .p_3()
                                    .child(
                                        div().text_xs().text_color(theme.muted_foreground).child(
                                            SharedString::from(crate::i18n::t(
                                                "graph.edges",
                                                crate::i18n::locale(cx),
                                            )),
                                        ),
                                    )
                                    .children(self.model.edge_list().into_iter().map(
                                        |(source, edge_type, rank, target)| {
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(SharedString::from(format!(
                                                    "{source} -[{edge_type} #{rank}]-> {target}"
                                                )))
                                        },
                                    )),
                            )
                            .child(
                                Button::new("graph-copy-vid")
                                    .label(crate::i18n::t(
                                        "graph.copySeedVid",
                                        crate::i18n::locale(cx),
                                    ))
                                    .icon(IconName::ClipboardCopy)
                                    .xsmall()
                                    .ghost()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let vid = this.seed_text(cx);
                                        if !vid.trim().is_empty() {
                                            cx.write_to_clipboard(
                                                gpui_kit::ClipboardItem::new_string(vid),
                                            );
                                            window.push_notification(
                                                Notification::info(t(
                                                    "graph.vidCopied",
                                                    crate::i18n::locale(cx),
                                                )),
                                                cx,
                                            );
                                        }
                                    })),
                            ),
                    ),
            )
    }
}

/// Viewport-relative position in logical pixels for pointer events.
fn viewport_point(position: gpui_kit::Point<gpui_kit::Pixels>) -> Point2 {
    Point2::new(f32::from(position.x), f32::from(position.y))
}
