use std::time::{Duration, Instant};

use anyhow::Context as _;
use gpui_kit::assets::IconName;
use gpui_kit::base::dock::{register_panel, Panel as BasePanel, PanelId};
use gpui_kit::base::{Disableable as _, FocusTrapElement as _};
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    command::{Command, CommandGroup, CommandItem, CommandState},
    dock::{panel_handle, DockArea, DockAreaState, DockEvent, DockLayout, DockPlacement, DockSkin},
    h_flex,
    menu::DropdownMenu as _,
    resizable::{h_resizable, resizable_panel, ResizableState},
    sidebar::{
        Sidebar, SidebarCollapsible, SidebarFooter, SidebarGroup, SidebarHeader, SidebarMenu,
        SidebarMenuItem,
    },
    status_bar::StatusBar,
    v_flex, ActiveTheme as _, Icon, IndexPath, Sizable as _,
};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, AnyWindowHandle, App, AppContext as _, ClickEvent,
    Context, Entity, Focusable as _, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Task, WeakEntity, Window,
};
use serde::{Deserialize, Serialize};

use crate::app::{
    CloseOverlay, Quit, ThemeDark, ThemeLight, ThemeSystem, ToggleCloseToTray, ToggleDensity,
    TogglePalette, ToggleShortcutHelp, ToggleTray,
};
use crate::components::kv_list;
use crate::design_tokens;
use crate::format;
use crate::i18n::{self, t};
use crate::metrics::{PAGE_PAD_X, SIDEBAR_MAX, SIDEBAR_MIN, SIDEBAR_W, WIDE_LAYOUT_MIN_W};
use crate::services::{connection_service, monitoring_service};
use crate::settings::{self, Density, ThemeModeSetting};
use crate::state::{self, AppState, Capability, ConnectionStatus};
use crate::theme;
use crate::views::{
    BatchPanel, ConfigPanel, ConsolePanel, DataBrowserPanel, FulltextPanel, FunctionsPanel,
    GraphPanel, MigrationPanel, MonitoringPanel, OverviewPanel, SchemaPanel, SessionsPanel,
    SyncPanel, TransactionsPanel, TransferPanel, UsersPanel, VectorPanel,
};

/// Bump when the default layout changes so stale persisted layouts reset.
const MAIN_DOCK_VERSION: usize = 5;
const MAIN_DOCK_ID: &str = "main-dock";
/// Debounce window before a layout change is written to disk.
const LAYOUT_SAVE_DELAY: Duration = Duration::from_secs(1);

/// Sidebar entry: label, icon and the panel it activates.
struct NavEntry {
    label: &'static str,
    icon: IconName,
}

// -- Main window --------------------------------------------------------------

/// Panel entities needed to build the default dock layout.
struct DefaultLayoutPanels {
    overview: Entity<OverviewPanel>,
    console: Entity<ConsolePanel>,
    schema: Entity<SchemaPanel>,
    data_browser: Entity<DataBrowserPanel>,
    graph: Entity<GraphPanel>,
    monitoring: Entity<MonitoringPanel>,
    transactions: Entity<TransactionsPanel>,
    sync: Entity<SyncPanel>,
    functions: Entity<FunctionsPanel>,
    config: Entity<ConfigPanel>,
    batch: Entity<BatchPanel>,
    transfer: Entity<TransferPanel>,
    users: Entity<UsersPanel>,
    sessions: Entity<SessionsPanel>,
    migration: Entity<MigrationPanel>,
    vector: Entity<VectorPanel>,
    fulltext: Entity<FulltextPanel>,
}

pub struct MainWindow {
    dock_area: Entity<DockArea>,
    overview: Entity<OverviewPanel>,
    console: Entity<ConsolePanel>,
    schema: Entity<SchemaPanel>,
    data_browser: Entity<DataBrowserPanel>,
    /// Shared state of the sidebar resize drag, so width survives re-renders.
    sidebar_state: Entity<ResizableState>,
    graph: Entity<GraphPanel>,
    monitoring: Entity<MonitoringPanel>,
    transactions: Entity<TransactionsPanel>,
    sync: Entity<SyncPanel>,
    functions: Entity<FunctionsPanel>,
    config: Entity<ConfigPanel>,
    batch: Entity<BatchPanel>,
    transfer: Entity<TransferPanel>,
    users: Entity<UsersPanel>,
    sessions: Entity<SessionsPanel>,
    migration: Entity<MigrationPanel>,
    vector: Entity<VectorPanel>,
    fulltext: Entity<FulltextPanel>,
    /// Sidebar highlight: the panel last opened from the sidebar.
    active_panel: &'static str,
    theme_mode: ThemeModeSetting,
    density: Density,
    sidebar_width: f32,
    sidebar_collapsed: bool,
    /// Last measured health round trip, shown in the workspace header.
    latency_ms: Option<u64>,
    probing: bool,
    /// Header health detail popover state.
    health_open: bool,
    health_loading: bool,
    health_detail: Option<serde_json::Value>,
    health_system: Option<serde_json::Value>,
    health_error: Option<SharedString>,
    health_checked_at: Option<Instant>,
    last_saved_layout: Option<DockAreaState>,
    /// Debounce for persisting a dragged sidebar width.
    _sidebar_save_task: Option<Task<()>>,
    window_handle: AnyWindowHandle,
    _save_layout_task: Option<Task<()>>,
    palette_open: bool,
    palette_state: Entity<CommandState>,
    shortcut_help_open: bool,
    /// Focus trap container and restore target for the shortcut help overlay.
    shortcut_help_focus: gpui_kit::FocusHandle,
    shortcut_help_return_focus: Option<gpui_kit::FocusHandle>,
}

impl MainWindow {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let window_handle = window.window_handle();
        let saved = settings::global(cx);
        let theme_mode = saved.theme_mode.unwrap_or_default();
        let density = if saved.density_user_set {
            saved.density
        } else {
            default_density_for_panel(OverviewPanel::PANEL_NAME)
        };
        if !saved.density_user_set && saved.density != density {
            settings::update(cx, |settings| settings.density = density);
        }
        let sidebar_width = saved
            .sidebar_width
            .unwrap_or(SIDEBAR_W)
            .clamp(SIDEBAR_MIN, SIDEBAR_MAX);
        let sidebar_collapsed = saved.sidebar_collapsed;

        let (dock_area, _) = DockSkin::dock_area(MAIN_DOCK_ID, Some(MAIN_DOCK_VERSION), window, cx);
        let sidebar_state = cx.new(|_| ResizableState::default());
        sidebar_state.update(cx, |state, cx| {
            state.resize_panel(0, px(sidebar_width), window, cx);
        });

        let overview = cx.new(|cx| OverviewPanel::new(window, cx));
        let console = cx.new(|cx| ConsolePanel::new(window, cx));
        let schema = cx.new(|cx| SchemaPanel::new(window, cx));
        let data_browser = cx.new(|cx| DataBrowserPanel::new(window, cx));
        let graph = cx.new(|cx| GraphPanel::new(window, cx));
        let monitoring = cx.new(|cx| MonitoringPanel::new(window, cx));
        let transactions = cx.new(|cx| TransactionsPanel::new(window, cx));
        let sync = cx.new(|cx| SyncPanel::new(window, cx));
        let functions = cx.new(|cx| FunctionsPanel::new(window, cx));
        let config = cx.new(|cx| ConfigPanel::new(window, cx));
        let batch = cx.new(|cx| BatchPanel::new(window, cx));
        let transfer = cx.new(|cx| TransferPanel::new(window, cx));
        let users = cx.new(|cx| UsersPanel::new(window, cx));
        let sessions = cx.new(|cx| SessionsPanel::new(window, cx));
        let migration = cx.new(|cx| MigrationPanel::new(window, cx));
        let vector = cx.new(|cx| VectorPanel::new(window, cx));
        let fulltext = cx.new(|cx| FulltextPanel::new(window, cx));
        let palette_state = cx.new(|cx| CommandState::new(window, cx));

        // The registry rebuilds panels when a persisted layout is restored;
        // handing it the live entities keeps panel identities stable across
        // restarts, so sidebar activation still selects the same tab.
        register_panel(cx, OverviewPanel::PANEL_NAME, {
            let overview = overview.clone();
            move |_, _, _| panel_handle(overview.clone())
        });
        register_panel(cx, ConsolePanel::PANEL_NAME, {
            let console = console.clone();
            move |_, _, _| panel_handle(console.clone())
        });
        register_panel(cx, SchemaPanel::PANEL_NAME, {
            let schema = schema.clone();
            move |_, _, _| panel_handle(schema.clone())
        });
        register_panel(cx, DataBrowserPanel::PANEL_NAME, {
            let data_browser = data_browser.clone();
            move |_, _, _| panel_handle(data_browser.clone())
        });
        register_panel(cx, GraphPanel::PANEL_NAME, {
            let graph = graph.clone();
            move |_, _, _| panel_handle(graph.clone())
        });
        register_panel(cx, MonitoringPanel::PANEL_NAME, {
            let monitoring = monitoring.clone();
            move |_, _, _| panel_handle(monitoring.clone())
        });
        register_panel(cx, TransactionsPanel::PANEL_NAME, {
            let transactions = transactions.clone();
            move |_, _, _| panel_handle(transactions.clone())
        });
        register_panel(cx, SyncPanel::PANEL_NAME, {
            let sync = sync.clone();
            move |_, _, _| panel_handle(sync.clone())
        });
        register_panel(cx, FunctionsPanel::PANEL_NAME, {
            let functions = functions.clone();
            move |_, _, _| panel_handle(functions.clone())
        });
        register_panel(cx, ConfigPanel::PANEL_NAME, {
            let config = config.clone();
            move |_, _, _| panel_handle(config.clone())
        });
        register_panel(cx, BatchPanel::PANEL_NAME, {
            let batch = batch.clone();
            move |_, _, _| panel_handle(batch.clone())
        });
        register_panel(cx, TransferPanel::PANEL_NAME, {
            let transfer = transfer.clone();
            move |_, _, _| panel_handle(transfer.clone())
        });
        register_panel(cx, UsersPanel::PANEL_NAME, {
            let users = users.clone();
            move |_, _, _| panel_handle(users.clone())
        });
        register_panel(cx, SessionsPanel::PANEL_NAME, {
            let sessions = sessions.clone();
            move |_, _, _| panel_handle(sessions.clone())
        });
        register_panel(cx, MigrationPanel::PANEL_NAME, {
            let migration = migration.clone();
            move |_, _, _| panel_handle(migration.clone())
        });
        register_panel(cx, VectorPanel::PANEL_NAME, {
            let vector = vector.clone();
            move |_, _, _| panel_handle(vector.clone())
        });
        register_panel(cx, FulltextPanel::PANEL_NAME, {
            let fulltext = fulltext.clone();
            move |_, _, _| panel_handle(fulltext.clone())
        });

        if load_layout(&dock_area, window, cx).is_err() {
            let panels = DefaultLayoutPanels {
                overview: overview.clone(),
                console: console.clone(),
                schema: schema.clone(),
                data_browser: data_browser.clone(),
                graph: graph.clone(),
                monitoring: monitoring.clone(),
                transactions: transactions.clone(),
                sync: sync.clone(),
                functions: functions.clone(),
                config: config.clone(),
                batch: batch.clone(),
                transfer: transfer.clone(),
                users: users.clone(),
                sessions: sessions.clone(),
                migration: migration.clone(),
                vector: vector.clone(),
                fulltext: fulltext.clone(),
            };
            reset_default_layout(panels, dock_area.downgrade(), window, cx);
        }

        cx.subscribe_in(
            &dock_area,
            window,
            |this, dock_area, ev: &DockEvent, window, cx| {
                if let DockEvent::LayoutChanged = ev {
                    this.schedule_layout_save(dock_area, window, cx);
                }
            },
        )
        .detach();

        // Persist window geometry and drop the tray icon on the way out.
        cx.on_app_quit(|this, cx| {
            _ = this.window_handle.update(cx, |_, window, cx| {
                crate::tray::persist_window_geometry(window, cx);
            });
            crate::tray::shutdown(cx);
            async {}
        })
        .detach();

        let mut window_state = Self {
            dock_area,
            overview,
            console,
            schema,
            data_browser,
            graph,
            monitoring,
            transactions,
            sync,
            functions,
            config,
            batch,
            transfer,
            users,
            sessions,
            migration,
            vector,
            fulltext,
            sidebar_state,
            active_panel: OverviewPanel::PANEL_NAME,
            theme_mode,
            density,
            sidebar_width,
            sidebar_collapsed,
            latency_ms: None,
            probing: false,
            health_open: false,
            health_loading: false,
            health_detail: None,
            health_system: None,
            health_error: None,
            health_checked_at: None,
            last_saved_layout: None,
            _sidebar_save_task: None,
            window_handle,
            _save_layout_task: None,
            palette_open: false,
            palette_state,
            shortcut_help_open: false,
            shortcut_help_focus: cx.focus_handle(),
            shortcut_help_return_focus: None,
        };
        window_state.probe_health(window, cx);
        window_state
    }

    /// Persist a dragged sidebar width after the drag settles.
    fn schedule_sidebar_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let width = self.sidebar_width;
        self._sidebar_save_task = Some(cx.spawn_in(window, async move |this, window| {
            window.background_executor().timer(LAYOUT_SAVE_DELAY).await;
            _ = this.update_in(window, move |_, _, cx| {
                settings::update(cx, |settings| settings.sidebar_width = Some(width));
            });
        }));
    }

    fn schedule_layout_save(
        &mut self,
        dock_area: &Entity<DockArea>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dock_area = dock_area.clone();
        self._save_layout_task = Some(cx.spawn_in(window, async move |this, window| {
            window.background_executor().timer(LAYOUT_SAVE_DELAY).await;
            _ = this.update_in(window, move |this, _, cx| {
                let state = dock_area.read(cx).dump(cx);
                if this.last_saved_layout.as_ref() == Some(&state) {
                    return;
                }
                save_layout_state(&state);
                this.last_saved_layout = Some(state);
            });
        }));
    }

    /// Show `panel` in the dock: select its tab when the area already holds
    /// it, otherwise merge it into the center tab group.
    fn activate_panel<P: BasePanel>(
        &mut self,
        panel: Entity<P>,
        name: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_panel = name;
        self.apply_panel_density(name, cx);
        let id = PanelId::from(panel.entity_id());
        self.dock_area.update(cx, |area, cx| {
            if area.panel(id).is_some() {
                area.select_panel(id, window, cx);
            } else {
                area.add_panel(panel, DockPlacement::Center, None, window, cx);
            }
        });
        cx.notify();
    }

    fn on_overview(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.overview.clone();
        self.activate_panel(panel, OverviewPanel::PANEL_NAME, window, cx);
    }

    fn on_console(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.console.clone();
        self.activate_panel(panel, ConsolePanel::PANEL_NAME, window, cx);
    }

    fn on_schema(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.schema.clone();
        self.activate_panel(panel, SchemaPanel::PANEL_NAME, window, cx);
    }

    fn on_data_browser(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.data_browser.clone();
        self.activate_panel(panel, DataBrowserPanel::PANEL_NAME, window, cx);
    }

    fn on_graph(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.graph.clone();
        self.activate_panel(panel, GraphPanel::PANEL_NAME, window, cx);
    }

    /// Switch to the graph panel; used when a console result import lands.
    pub(crate) fn activate_graph(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.graph.clone();
        self.activate_panel(panel, GraphPanel::PANEL_NAME, window, cx);
    }

    fn on_monitoring(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.monitoring.clone();
        self.activate_panel(panel, MonitoringPanel::PANEL_NAME, window, cx);
    }

    fn on_transactions(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.transactions.clone();
        self.activate_panel(panel, TransactionsPanel::PANEL_NAME, window, cx);
    }

    fn on_sync(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.sync.clone();
        self.activate_panel(panel, SyncPanel::PANEL_NAME, window, cx);
    }

    fn on_functions(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.functions.clone();
        self.activate_panel(panel, FunctionsPanel::PANEL_NAME, window, cx);
    }

    fn on_config(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.config.clone();
        self.activate_panel(panel, ConfigPanel::PANEL_NAME, window, cx);
    }

    // -- Command palette (Ctrl+K) --------------------------------------------

    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shortcut_help_open = false;
        self.shortcut_help_return_focus = None;
        self.health_open = false;
        self.palette_open = true;
        let state = self.palette_state.clone();
        window.defer(cx, move |window, cx| {
            state.read(cx).focus_handle(cx).focus(window, cx);
        });
        cx.notify();
    }

    fn on_toggle_palette(
        &mut self,
        _: &TogglePalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.palette_open {
            self.close_palette(cx);
        } else {
            self.open_palette(window, cx);
        }
    }

    fn close_palette(&mut self, cx: &mut Context<Self>) {
        self.palette_open = false;
        cx.notify();
    }

    fn on_toggle_shortcut_help(
        &mut self,
        _: &ToggleShortcutHelp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.shortcut_help_open {
            self.close_shortcut_help(window, cx);
            return;
        }
        self.shortcut_help_open = true;
        self.palette_open = false;
        self.health_open = false;
        self.shortcut_help_return_focus = window.focused(cx);
        let focus = self.shortcut_help_focus.clone();
        window.defer(cx, move |window, cx| focus.focus(window, cx));
        cx.notify();
    }

    fn close_shortcut_help(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shortcut_help_open = false;
        if let Some(focus) = self.shortcut_help_return_focus.take() {
            focus.focus(window, cx);
        }
        cx.notify();
    }

    fn on_close_overlay(&mut self, _: &CloseOverlay, window: &mut Window, cx: &mut Context<Self>) {
        if self.shortcut_help_open {
            self.close_shortcut_help(window, cx);
        } else if self.palette_open {
            self.close_palette(cx);
        } else if self.health_open {
            self.health_open = false;
            cx.notify();
        }
    }

    fn on_toggle_density(&mut self, _: &ToggleDensity, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_density(cx);
    }

    /// Activate the palette row at `index`: panels by position in the
    /// capability-filtered panel list, then the two console actions.
    /// Theme rows dispatch their own actions.
    fn confirm_palette(&mut self, index: IndexPath, window: &mut Window, cx: &mut Context<Self>) {
        match (index.section, index.row) {
            (0, row) => self.activate_palette_panel(row, window, cx),
            (1, 0) => {
                let console = self.console.clone();
                self.activate_panel(console.clone(), ConsolePanel::PANEL_NAME, window, cx);
                console.update(cx, |console, cx| console.run_now(window, cx));
            }
            (1, 1) => {
                let console = self.console.clone();
                self.activate_panel(console.clone(), ConsolePanel::PANEL_NAME, window, cx);
                console.update(cx, |console, cx| console.toggle_stream(cx));
            }
            _ => {}
        }
        self.close_palette(cx);
    }

    /// Palette panels visible to the signed-in identity, in display order.
    /// Render and activation share this list so filtering can never
    /// desynchronize the row positions.
    fn visible_palette_panels(cx: &App) -> Vec<PalettePanel> {
        let state = AppState::global(cx).read(cx);
        palette_panels(
            state.can(Capability::ManageUsers),
            state.can(Capability::ManageBatch),
            cx,
        )
    }

    fn activate_palette_panel(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let panels = Self::visible_palette_panels(cx);
        let Some(panel) = panels.get(row) else {
            return;
        };
        match panel.target {
            PaletteTarget::Overview => {
                self.activate_panel(self.overview.clone(), OverviewPanel::PANEL_NAME, window, cx)
            }
            PaletteTarget::Console => {
                self.activate_panel(self.console.clone(), ConsolePanel::PANEL_NAME, window, cx)
            }
            PaletteTarget::Schema => {
                self.activate_panel(self.schema.clone(), SchemaPanel::PANEL_NAME, window, cx)
            }
            PaletteTarget::DataBrowser => self.activate_panel(
                self.data_browser.clone(),
                DataBrowserPanel::PANEL_NAME,
                window,
                cx,
            ),
            PaletteTarget::Graph => {
                self.activate_panel(self.graph.clone(), GraphPanel::PANEL_NAME, window, cx)
            }
            PaletteTarget::Monitoring => self.activate_panel(
                self.monitoring.clone(),
                MonitoringPanel::PANEL_NAME,
                window,
                cx,
            ),
            PaletteTarget::Transactions => self.activate_panel(
                self.transactions.clone(),
                TransactionsPanel::PANEL_NAME,
                window,
                cx,
            ),
            PaletteTarget::Sync => {
                self.activate_panel(self.sync.clone(), SyncPanel::PANEL_NAME, window, cx)
            }
            PaletteTarget::Functions => self.activate_panel(
                self.functions.clone(),
                FunctionsPanel::PANEL_NAME,
                window,
                cx,
            ),
            PaletteTarget::Config => {
                self.activate_panel(self.config.clone(), ConfigPanel::PANEL_NAME, window, cx)
            }
            PaletteTarget::Batch => {
                self.activate_panel(self.batch.clone(), BatchPanel::PANEL_NAME, window, cx)
            }
            PaletteTarget::Transfer => {
                self.activate_panel(self.transfer.clone(), TransferPanel::PANEL_NAME, window, cx)
            }
            PaletteTarget::Users => {
                self.activate_panel(self.users.clone(), UsersPanel::PANEL_NAME, window, cx)
            }
            PaletteTarget::Sessions => {
                self.activate_panel(self.sessions.clone(), SessionsPanel::PANEL_NAME, window, cx)
            }
            PaletteTarget::Migration => self.activate_panel(
                self.migration.clone(),
                MigrationPanel::PANEL_NAME,
                window,
                cx,
            ),
            PaletteTarget::Vector => {
                self.activate_panel(self.vector.clone(), VectorPanel::PANEL_NAME, window, cx)
            }
            PaletteTarget::Fulltext => {
                self.activate_panel(self.fulltext.clone(), FulltextPanel::PANEL_NAME, window, cx)
            }
        }
    }

    fn render_shortcut_help(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = crate::i18n::locale(cx);
        #[cfg(target_os = "macos")]
        let modifier = "⌘";
        #[cfg(not(target_os = "macos"))]
        let modifier = "Ctrl";
        let row = |label_key: &'static str, keys: String| {
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_4()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(t(label_key, locale)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px_2()
                        .py_0p5()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary)
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(keys)),
                )
        };
        let section_title = |key: &'static str| {
            div()
                .text_xs()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .child(t(key, locale))
        };

        div()
            .absolute()
            .inset_0()
            .flex()
            .items_start()
            .justify_center()
            .bg(theme.overlay)
            .focus_trap("shortcut-help-overlay", &self.shortcut_help_focus)
            .on_click(cx.listener(|this, _, window, cx| this.close_shortcut_help(window, cx)))
            .child(
                div()
                    .w(px(540.))
                    .mt(px(96.))
                    .p(px(16.))
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .shadow(design_tokens::card_shadow(theme.mode.is_dark()))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(t("shortcuts.title", locale)),
                            )
                            .child(
                                Button::new("shortcut-help-close")
                                    .icon(IconName::X)
                                    .xsmall()
                                    .ghost()
                                    .tooltip(t("common.close", locale))
                                    .accessibility_label(t("common.close", locale))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_shortcut_help(window, cx)
                                    })),
                            ),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .gap_2()
                            .mt(px(12.))
                            .child(section_title("shortcuts.global"))
                            .child(row("shortcuts.palette", format!("{modifier} K")))
                            .child(row("shortcuts.help", "F1".to_string()))
                            .child(row("shortcuts.themeLight", format!("{modifier} Shift L")))
                            .child(row("shortcuts.themeDark", format!("{modifier} Shift D")))
                            .child(row("shortcuts.themeSystem", format!("{modifier} Shift S")))
                            .child(section_title("shortcuts.console"))
                            .child(row("shortcuts.execute", format!("{modifier} Enter")))
                            .child(row("shortcuts.focusEditor", format!("{modifier} L")))
                            .child(row("shortcuts.history", format!("{modifier} H")))
                            .child(row("shortcuts.views", format!("{modifier} 1 / 2 / 3"))),
                    ),
            )
    }

    fn render_palette(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let state = self.palette_state.clone();
        let owner = cx.entity().downgrade();
        let cancel_owner = cx.entity().downgrade();

        div()
            .absolute()
            .inset_0()
            .flex()
            .items_start()
            .justify_center()
            .bg(theme.overlay)
            .child(
                div()
                    .w(px(560.))
                    .mt(px(96.))
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .child(
                        Command::new(&state)
                            .placeholder(crate::i18n::t(
                                "common.commandSearch",
                                crate::i18n::locale(cx),
                            ))
                            .group(
                                CommandGroup::new()
                                    .label(crate::i18n::t("common.panels", crate::i18n::locale(cx)))
                                    .items(Self::visible_palette_panels(cx).into_iter().map(
                                        |panel| {
                                            palette_item(panel.label, panel.icon, panel.keyword)
                                        },
                                    )),
                            )
                            .group(
                                CommandGroup::new()
                                    .label(crate::i18n::t(
                                        "common.consoleGroup",
                                        crate::i18n::locale(cx),
                                    ))
                                    .items(vec![
                                        CommandItem::new()
                                            .label(crate::i18n::t(
                                                "common.runEditorQuery",
                                                crate::i18n::locale(cx),
                                            ))
                                            .icon(IconName::Play)
                                            .keywords(["run", "execute"]),
                                        CommandItem::new()
                                            .label(crate::i18n::t(
                                                "common.toggleStream",
                                                crate::i18n::locale(cx),
                                            ))
                                            .icon(IconName::Zap)
                                            .keywords(["stream", "sse"]),
                                    ]),
                            )
                            .group(
                                CommandGroup::new()
                                    .label(crate::i18n::t(
                                        "common.themeGroup",
                                        crate::i18n::locale(cx),
                                    ))
                                    .items(vec![
                                        CommandItem::new()
                                            .label(crate::i18n::t(
                                                "common.lightTheme",
                                                crate::i18n::locale(cx),
                                            ))
                                            .icon(IconName::Sun)
                                            .action(Box::new(ThemeLight)),
                                        CommandItem::new()
                                            .label(crate::i18n::t(
                                                "common.darkTheme",
                                                crate::i18n::locale(cx),
                                            ))
                                            .icon(IconName::Moon)
                                            .action(Box::new(ThemeDark)),
                                        CommandItem::new()
                                            .label(crate::i18n::t(
                                                "common.systemTheme",
                                                crate::i18n::locale(cx),
                                            ))
                                            .icon(IconName::Monitor)
                                            .action(Box::new(ThemeSystem)),
                                        CommandItem::new()
                                            .label(crate::i18n::t(
                                                "common.toggleDensity",
                                                crate::i18n::locale(cx),
                                            ))
                                            .icon(IconName::Rows3)
                                            .action(Box::new(ToggleDensity)),
                                    ]),
                            )
                            .group(
                                CommandGroup::new()
                                    .label(crate::i18n::t(
                                        "shortcuts.title",
                                        crate::i18n::locale(cx),
                                    ))
                                    .items(vec![CommandItem::new()
                                        .label(crate::i18n::t(
                                            "shortcuts.title",
                                            crate::i18n::locale(cx),
                                        ))
                                        .icon(IconName::CircleQuestionMark)
                                        .keywords(["shortcut", "keyboard", "help"])
                                        .action(Box::new(ToggleShortcutHelp))]),
                            )
                            .on_confirm(move |index, window, cx| {
                                _ = owner.update(cx, |this, cx| {
                                    this.confirm_palette(index, window, cx);
                                });
                            })
                            .on_cancel(move |_, cx| {
                                _ = cancel_owner.update(cx, |this, cx| {
                                    this.close_palette(cx);
                                });
                            }),
                    ),
            )
    }

    fn on_batch(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.batch.clone();
        self.activate_panel(panel, BatchPanel::PANEL_NAME, window, cx);
    }

    fn on_transfer(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.transfer.clone();
        self.activate_panel(panel, TransferPanel::PANEL_NAME, window, cx);
    }

    fn on_users(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.users.clone();
        self.activate_panel(panel, UsersPanel::PANEL_NAME, window, cx);
    }

    fn on_sessions(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.sessions.clone();
        self.activate_panel(panel, SessionsPanel::PANEL_NAME, window, cx);
    }

    fn on_migration(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.migration.clone();
        self.activate_panel(panel, MigrationPanel::PANEL_NAME, window, cx);
    }

    fn on_vector(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.vector.clone();
        self.activate_panel(panel, VectorPanel::PANEL_NAME, window, cx);
    }

    fn on_fulltext(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.fulltext.clone();
        self.activate_panel(panel, FulltextPanel::PANEL_NAME, window, cx);
    }

    fn on_space_jump(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let panel = self.schema.clone();
        self.activate_panel(panel, SchemaPanel::PANEL_NAME, window, cx);
    }

    /// End the session server-side and drop back to the sign-in screen. The
    /// local session is cleared even when the server cannot be reached.
    fn on_logout(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let task = connection_service::disconnect(cx);
        cx.spawn(async move |this, cx| {
            let _ = task.await;
            this.update(cx, |_, cx| {
                AppState::global(cx).update(cx, |state, cx| state.set_disconnected(cx));
            })
            .ok();
        })
        .detach();
    }

    fn apply_theme(&mut self, mode: ThemeModeSetting, window: &mut Window, cx: &mut Context<Self>) {
        self.theme_mode = mode;
        settings::update(cx, |settings| settings.theme_mode = Some(mode));
        theme::set_mode(mode, Some(window), cx);
        cx.notify();
    }

    fn set_density(&mut self, density: Density, cx: &mut Context<Self>) {
        self.density = density;
        settings::update(cx, |settings| {
            settings.density = density;
            settings.density_user_set = true;
        });
        cx.notify();
    }

    fn toggle_density(&mut self, cx: &mut Context<Self>) {
        self.set_density(self.density.toggled(), cx);
    }

    /// Apply the panel default density until the user picks one explicitly.
    fn apply_panel_density(&mut self, panel: &str, cx: &mut Context<Self>) {
        if settings::global(cx).density_user_set {
            return;
        }
        let density = default_density_for_panel(panel);
        if self.density == density && settings::global(cx).density == density {
            return;
        }
        self.density = density;
        settings::update(cx, |settings| settings.density = density);
        cx.notify();
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        let collapsed = self.sidebar_collapsed;
        settings::update(cx, |settings| settings.sidebar_collapsed = collapsed);
        cx.notify();
    }

    /// Measure one health round trip for the header indicator.
    fn probe_health(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.probing {
            return;
        }
        self.probing = true;
        let started = Instant::now();
        let task = connection_service::health(cx);
        cx.spawn_in(window, async move |this, window| {
            let healthy = task.await;
            let elapsed = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u64;
            _ = this.update_in(window, |this, _, cx| {
                this.probing = false;
                this.latency_ms = healthy.then_some(elapsed);
                cx.notify();
            });
        })
        .detach();
    }

    /// Open or close the header health popover, fetching detail lazily when
    /// it opens.
    fn toggle_health_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.health_open = !self.health_open;
        if self.health_open {
            self.fetch_health_detail(window, cx);
            return;
        }
        cx.notify();
    }

    /// Fetch the full health payload and ifconfig-style system snapshot for
    /// the header popover.
    fn fetch_health_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.health_loading {
            return;
        }
        self.health_loading = true;
        self.health_error = None;
        cx.notify();
        let started = Instant::now();
        let detail_task = connection_service::health_detail(cx);
        let system_task = monitoring_service::system(cx);
        cx.spawn_in(window, async move |this, window| {
            let detail = detail_task.await;
            let system = system_task.await;
            let elapsed = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u64;
            _ = this.update_in(window, |this, _, cx| {
                this.health_loading = false;
                this.health_checked_at = Some(Instant::now());
                match detail {
                    Ok(detail) => {
                        this.health_detail = Some(detail);
                        this.latency_ms = Some(elapsed);
                        this.health_error = None;
                    }
                    Err(error) => {
                        this.health_detail = None;
                        this.latency_ms = None;
                        crate::error_report::set_inline_error(&mut this.health_error, &error, cx);
                    }
                }
                if let Ok(system) = system {
                    this.health_system = Some(system);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Floating health detail card anchored beneath the workspace header.
    fn render_health_popover(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = i18n::locale(cx);
        let empty = t("common.emptyValue", locale);
        let (status, endpoint) = {
            let status = AppState::global(cx).read(cx).status;
            let endpoint = settings::global(cx)
                .last_connection
                .as_ref()
                .map(|connection| format!("{}:{}", connection.host, connection.port))
                .unwrap_or_else(|| empty.to_string());
            (status, endpoint)
        };
        let (dot, status_text) = match status {
            ConnectionStatus::Disconnected => {
                (theme.muted_foreground, t("status.disconnected", locale))
            }
            ConnectionStatus::Connecting => (theme.warning, t("status.connecting", locale)),
            ConnectionStatus::Connected => (theme.success, t("status.connected", locale)),
            ConnectionStatus::Unhealthy => (theme.danger, t("status.unhealthy", locale)),
        };
        let mut rows: Vec<(SharedString, SharedString)> = vec![
            (
                t("health.status", locale).into(),
                SharedString::from(status_text),
            ),
            (
                t("health.endpoint", locale).into(),
                SharedString::from(endpoint),
            ),
        ];
        if let Some(detail) = &self.health_detail {
            let service = detail
                .get("service")
                .and_then(|value| value.as_str())
                .unwrap_or(empty)
                .to_string();
            let version = detail
                .get("version")
                .and_then(|value| value.as_str())
                .unwrap_or(empty)
                .to_string();
            let health_text = match detail.get("status").and_then(|value| value.as_str()) {
                Some(value) if value.eq_ignore_ascii_case("healthy") => t("health.healthy", locale),
                Some(_) => t("health.unhealthy", locale),
                None => empty,
            };
            rows.push((
                t("health.service", locale).into(),
                SharedString::from(service),
            ));
            rows.push((
                t("health.version", locale).into(),
                SharedString::from(version),
            ));
            rows.push((
                t("health.healthStatus", locale).into(),
                SharedString::from(health_text),
            ));
        }
        let latency = self
            .latency_ms
            .map(|ms| format!("{ms} ms"))
            .unwrap_or_else(|| empty.to_string());
        rows.push((
            t("health.latency", locale).into(),
            SharedString::from(latency),
        ));
        if let Some(system) = &self.health_system {
            let memory = monitoring_service::number_at(system, "process_memory_bytes");
            rows.push((
                t("health.processMemory", locale).into(),
                SharedString::from(format::bytes(memory, empty)),
            ));
            let disk = monitoring_service::number_at(system, "data_dir_size_bytes");
            rows.push((
                t("health.diskUsage", locale).into(),
                SharedString::from(format::bytes(disk, empty)),
            ));
            let connections = monitoring_service::number_at(system, "connections.active");
            rows.push((
                t("health.activeConnections", locale).into(),
                SharedString::from(format::count(connections, empty)),
            ));
        }
        let last_check = self
            .health_checked_at
            .map(|at| format::uptime(Some(at.elapsed().as_secs_f64()), locale, empty))
            .unwrap_or_else(|| empty.to_string());
        rows.push((
            t("health.lastCheck", locale).into(),
            SharedString::from(last_check),
        ));

        div()
            .absolute()
            .inset_0()
            .child(
                div()
                    .id("health-backdrop")
                    .absolute()
                    .inset_0()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.health_open = false;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("health-popover")
                    .occlude()
                    .absolute()
                    .top(px(crate::metrics::HEADER_H + 4.))
                    .right(px(PAGE_PAD_X))
                    .w(px(340.))
                    .p_3()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .shadow(design_tokens::card_shadow(theme.mode.is_dark()))
                    .on_click(cx.listener(|_, _, _, cx| cx.stop_propagation()))
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().size(px(8.)).rounded_full().bg(dot))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child(t("health.title", locale)),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        Button::new("health-refresh")
                                            .icon(IconName::RefreshCw)
                                            .xsmall()
                                            .ghost()
                                            .disabled(self.health_loading)
                                            .tooltip(t("common.refresh", locale))
                                            .accessibility_label(t("common.refresh", locale))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.fetch_health_detail(window, cx)
                                            })),
                                    )
                                    .child(
                                        Button::new("health-close")
                                            .icon(IconName::X)
                                            .xsmall()
                                            .ghost()
                                            .tooltip(t("common.close", locale))
                                            .accessibility_label(t("common.close", locale))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.health_open = false;
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(div().mt(px(8.)).child(kv_list(rows, cx)))
                    .when_some(self.health_error.clone(), |panel, message| {
                        panel.child(
                            div().mt(px(8.)).child(
                                gpui_kit::component::alert::Alert::error("health-error", message)
                                    .small(),
                            ),
                        )
                    }),
            )
    }

    fn on_quit(&mut self, _: &Quit, _: &mut Window, cx: &mut Context<Self>) {
        crate::tray::quit(cx);
    }

    fn on_theme_light(&mut self, _: &ThemeLight, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_theme(ThemeModeSetting::Light, window, cx);
    }

    fn on_theme_dark(&mut self, _: &ThemeDark, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_theme(ThemeModeSetting::Dark, window, cx);
    }

    fn on_theme_system(&mut self, _: &ThemeSystem, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_theme(ThemeModeSetting::System, window, cx);
    }

    fn on_toggle_tray(&mut self, _: &ToggleTray, _: &mut Window, cx: &mut Context<Self>) {
        let enabled = !settings::global(cx).tray_enabled;
        settings::update(cx, |settings| settings.tray_enabled = enabled);
        crate::tray::sync(cx);
        cx.notify();
    }

    fn on_toggle_close_to_tray(
        &mut self,
        _: &ToggleCloseToTray,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let enabled = !settings::global(cx).close_to_tray;
        settings::update(cx, |settings| settings.close_to_tray = enabled);
        cx.notify();
    }

    fn nav_item(&self, entry: NavEntry, active: bool, cx: &mut Context<Self>) -> SidebarMenuItem {
        let accent = design_tokens::color("--color-nav-accent", cx.theme().mode.is_dark());
        let clear = accent.opacity(0.0);
        let locale = state::AppState::global(cx).read(cx).locale;
        let label = t(nav_key(entry.label), locale);
        SidebarMenuItem::new(label)
            .icon(entry.icon)
            .active(active)
            .border_l(px(3.))
            .border_color(if active { accent } else { clear })
            .accessibility_label(label.to_string())
    }

    fn render_sidebar(&mut self, collapsed: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let (can_manage, can_batch, locale) = {
            let state = state::AppState::global(cx).read(cx);
            (
                state.can_manage(),
                state.can(Capability::ManageBatch),
                state.locale,
            )
        };
        let active = self.active_panel;

        Sidebar::new("main-sidebar")
            .w(px(self.sidebar_width))
            .collapsible(SidebarCollapsible::Icon)
            .collapsed(collapsed)
            .header(
                SidebarHeader::new().child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .size_6()
                                .flex_shrink_0()
                                .rounded(cx.theme().radius)
                                .bg(cx.theme().sidebar_primary)
                                .text_color(cx.theme().sidebar_primary_foreground)
                                .child(Icon::new(IconName::GalleryVerticalEnd)),
                        )
                        .child(
                            v_flex()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .text_size(px(16.))
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(cx.theme().sidebar_accent_foreground)
                                        .child(SharedString::from("Linkrs")),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(cx.theme().sidebar_foreground.opacity(0.7))
                                        .child(SharedString::from(t(
                                            "common.graphDatabase",
                                            locale,
                                        ))),
                                ),
                        ),
                ),
            )
            .child(
                SidebarGroup::new(t("nav.query", locale)).child(
                    SidebarMenu::new().children([
                        self.nav_item(
                            NavEntry {
                                label: "Overview",
                                icon: IconName::LayoutDashboard,
                            },
                            active == OverviewPanel::PANEL_NAME,
                            cx,
                        )
                        .on_click(cx.listener(Self::on_overview)),
                        self.nav_item(
                            NavEntry {
                                label: crate::i18n::t(
                                    "common.consoleGroup",
                                    crate::i18n::locale(cx),
                                )
                                .into(),
                                icon: IconName::Keyboard,
                            },
                            active == ConsolePanel::PANEL_NAME,
                            cx,
                        )
                        .on_click(cx.listener(Self::on_console)),
                        self.nav_item(
                            NavEntry {
                                label: crate::i18n::t("nav.dataBrowser", crate::i18n::locale(cx))
                                    .into(),
                                icon: IconName::Table,
                            },
                            active == DataBrowserPanel::PANEL_NAME,
                            cx,
                        )
                        .on_click(cx.listener(Self::on_data_browser)),
                        self.nav_item(
                            NavEntry {
                                label: crate::i18n::t("nav.graph", crate::i18n::locale(cx)).into(),
                                icon: IconName::Link2,
                            },
                            active == GraphPanel::PANEL_NAME,
                            cx,
                        )
                        .on_click(cx.listener(Self::on_graph)),
                    ]),
                ),
            )
            .child({
                let mut items = Vec::new();
                items.push(
                    self.nav_item(
                        NavEntry {
                            label: crate::i18n::t("nav.schema", crate::i18n::locale(cx)).into(),
                            icon: IconName::Database,
                        },
                        active == SchemaPanel::PANEL_NAME,
                        cx,
                    )
                    .on_click(cx.listener(Self::on_schema)),
                );
                if can_batch {
                    items.push(
                        self.nav_item(
                            NavEntry {
                                label: crate::i18n::t("nav.batch", crate::i18n::locale(cx)).into(),
                                icon: IconName::Package,
                            },
                            active == BatchPanel::PANEL_NAME,
                            cx,
                        )
                        .on_click(cx.listener(Self::on_batch)),
                    );
                }
                items.push(
                    self.nav_item(
                        NavEntry {
                            label: crate::i18n::t("nav.transfer", crate::i18n::locale(cx)).into(),
                            icon: IconName::Repeat,
                        },
                        active == TransferPanel::PANEL_NAME,
                        cx,
                    )
                    .on_click(cx.listener(Self::on_transfer)),
                );
                items.push(
                    self.nav_item(
                        NavEntry {
                            label: crate::i18n::t("nav.migration", crate::i18n::locale(cx)).into(),
                            icon: IconName::Route,
                        },
                        active == MigrationPanel::PANEL_NAME,
                        cx,
                    )
                    .on_click(cx.listener(Self::on_migration)),
                );
                items.push(
                    self.nav_item(
                        NavEntry {
                            label: crate::i18n::t("nav.vector", crate::i18n::locale(cx)).into(),
                            icon: IconName::MemoryStick,
                        },
                        active == VectorPanel::PANEL_NAME,
                        cx,
                    )
                    .on_click(cx.listener(Self::on_vector)),
                );
                items.push(
                    self.nav_item(
                        NavEntry {
                            label: crate::i18n::t("nav.fulltext", crate::i18n::locale(cx)).into(),
                            icon: IconName::Search,
                        },
                        active == FulltextPanel::PANEL_NAME,
                        cx,
                    )
                    .on_click(cx.listener(Self::on_fulltext)),
                );
                items.push(
                    self.nav_item(
                        NavEntry {
                            label: crate::i18n::t("nav.functions", crate::i18n::locale(cx)).into(),
                            icon: IconName::Braces,
                        },
                        active == FunctionsPanel::PANEL_NAME,
                        cx,
                    )
                    .on_click(cx.listener(Self::on_functions)),
                );
                SidebarGroup::new(t("nav.data", locale)).child(SidebarMenu::new().children(items))
            })
            .child({
                let mut items = Vec::new();
                items.push(
                    self.nav_item(
                        NavEntry {
                            label: crate::i18n::t("nav.monitoring", crate::i18n::locale(cx)).into(),
                            icon: IconName::ChartLine,
                        },
                        active == MonitoringPanel::PANEL_NAME,
                        cx,
                    )
                    .on_click(cx.listener(Self::on_monitoring)),
                );
                if can_manage {
                    items.push(
                        self.nav_item(
                            NavEntry {
                                label: crate::i18n::t("nav.sessions", crate::i18n::locale(cx))
                                    .into(),
                                icon: IconName::PlugZap,
                            },
                            active == SessionsPanel::PANEL_NAME,
                            cx,
                        )
                        .on_click(cx.listener(Self::on_sessions)),
                    );
                }
                items.push(
                    self.nav_item(
                        NavEntry {
                            label: crate::i18n::t("nav.transactions", crate::i18n::locale(cx))
                                .into(),
                            icon: IconName::Activity,
                        },
                        active == TransactionsPanel::PANEL_NAME,
                        cx,
                    )
                    .on_click(cx.listener(Self::on_transactions)),
                );
                items.push(
                    self.nav_item(
                        NavEntry {
                            label: crate::i18n::t("nav.sync", crate::i18n::locale(cx)).into(),
                            icon: IconName::RefreshCw,
                        },
                        active == SyncPanel::PANEL_NAME,
                        cx,
                    )
                    .on_click(cx.listener(Self::on_sync)),
                );
                if can_manage {
                    items.push(
                        self.nav_item(
                            NavEntry {
                                label: crate::i18n::t("nav.users", crate::i18n::locale(cx)).into(),
                                icon: IconName::Users,
                            },
                            active == UsersPanel::PANEL_NAME,
                            cx,
                        )
                        .on_click(cx.listener(Self::on_users)),
                    );
                }
                items.push(
                    self.nav_item(
                        NavEntry {
                            label: crate::i18n::t("nav.config", crate::i18n::locale(cx)).into(),
                            icon: IconName::SlidersHorizontal,
                        },
                        active == ConfigPanel::PANEL_NAME,
                        cx,
                    )
                    .on_click(cx.listener(Self::on_config)),
                );
                SidebarGroup::new(t("nav.management", locale))
                    .child(SidebarMenu::new().children(items))
            })
            .footer(
                SidebarFooter::new().child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("sidebar-toggle")
                                .icon(
                                    Icon::new(if collapsed {
                                        IconName::PanelLeftOpen
                                    } else {
                                        IconName::PanelLeftClose
                                    })
                                    .size_4(),
                                )
                                .ghost()
                                .small()
                                .aria_expanded(!collapsed)
                                .tooltip(t("nav.toggle", locale))
                                .accessibility_label(t("nav.toggle", locale))
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                        ),
                ),
            )
    }

    /// Workspace header: space context, health, density, language, theme and
    /// the signed-in account. Mirrors the web studio's top bar.
    fn render_header(&mut self, narrow: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let (status, space, user, role, locale) = {
            let state = state::AppState::global(cx).read(cx);
            (
                state.status,
                state.space.clone(),
                state.user.clone(),
                state.ui_role(),
                state.locale,
            )
        };
        let (dot, status_text) = match status {
            ConnectionStatus::Disconnected => {
                (theme.muted_foreground, t("status.disconnected", locale))
            }
            ConnectionStatus::Connecting => (theme.warning, t("status.connecting", locale)),
            ConnectionStatus::Connected => (theme.success, t("status.connected", locale)),
            ConnectionStatus::Unhealthy => (theme.danger, t("status.unhealthy", locale)),
        };
        let latency = self
            .latency_ms
            .map(|ms| format!("{ms} ms"))
            .unwrap_or_else(|| t("common.emptyValue", locale).to_string());
        let density_label = match self.density {
            Density::Comfortable => t("header.densityComfortable", locale),
            Density::Dense => t("header.densityDense", locale),
        };
        let theme_label = match self.theme_mode {
            ThemeModeSetting::System => t("status.themeSystem", locale),
            ThemeModeSetting::Light => t("status.themeLight", locale),
            ThemeModeSetting::Dark => t("status.themeDark", locale),
        };
        // Narrow windows keep the icons only; the text labels would crowd
        // the health capsule and the account block out of the header.
        let density_button = {
            let button = Button::new("header-density").icon(IconName::Rows3);
            let button = if narrow {
                button
            } else {
                button.label(density_label)
            };
            button
                .ghost()
                .small()
                .tooltip(t("header.density", locale))
                .accessibility_label(t("header.density", locale))
                .on_click(cx.listener(|this, _, _, cx| this.toggle_density(cx)))
        };
        let language_button = {
            let button = Button::new("header-language").icon(IconName::Globe);
            let button = if narrow {
                button
            } else {
                button.label(t(
                    match locale {
                        settings::Locale::En => "language.en",
                        settings::Locale::Zh => "language.zh",
                    },
                    locale,
                ))
            };
            button
                .ghost()
                .small()
                .tooltip(t("header.language", locale))
                .accessibility_label(t("header.language", locale))
                .on_click(cx.listener(|_, _, _, cx| {
                    let next = match AppState::global(cx).read(cx).locale {
                        settings::Locale::En => settings::Locale::Zh,
                        settings::Locale::Zh => settings::Locale::En,
                    };
                    i18n::set_locale(next, cx);
                    crate::tray::refresh_menu(cx);
                    cx.notify();
                }))
        };
        let tray_enabled = settings::global(cx).tray_enabled;
        let close_to_tray = settings::global(cx).close_to_tray;
        let preferences_button = Button::new("header-preferences")
            .icon(IconName::Settings)
            .ghost()
            .small()
            .tooltip(t("tray.preferences", locale))
            .accessibility_label(t("tray.preferences", locale))
            .dropdown_menu(move |menu, _, _| {
                menu.menu_with_check(
                    t("tray.trayIcon", locale),
                    tray_enabled,
                    Box::new(ToggleTray),
                )
                .menu_with_check(
                    t("tray.closeToTray", locale),
                    close_to_tray,
                    Box::new(ToggleCloseToTray),
                )
            });
        let theme_button = {
            let button = Button::new("header-theme").icon(match self.theme_mode {
                ThemeModeSetting::System => IconName::Monitor,
                ThemeModeSetting::Light => IconName::Sun,
                ThemeModeSetting::Dark => IconName::Moon,
            });
            let button = if narrow {
                button
            } else {
                button.label(theme_label)
            };
            button
                .ghost()
                .small()
                .tooltip(theme_label)
                .dropdown_menu(move |menu, _, _| {
                    menu.menu(t("status.themeLight", locale), Box::new(ThemeLight))
                        .menu(t("status.themeDark", locale), Box::new(ThemeDark))
                        .menu(t("status.themeSystem", locale), Box::new(ThemeSystem))
                })
        };

        let palette_button = Button::new("header-palette")
            .icon(IconName::Search)
            .ghost()
            .small()
            .tooltip(t("header.paletteHint", locale))
            .accessibility_label(t("header.palette", locale))
            .on_click(cx.listener(|this, _, window, cx| this.open_palette(window, cx)));

        h_flex()
            .h(px(crate::metrics::HEADER_H))
            .w_full()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .px(px(PAGE_PAD_X))
            .bg(theme.popover)
            .border_b_1()
            .border_color(theme.border)
            .child(
                Button::new("header-space")
                    .icon(IconName::LayoutDashboard)
                    .label(
                        space
                            .clone()
                            .unwrap_or_else(|| SharedString::from(t("header.noSpace", locale))),
                    )
                    .ghost()
                    .small()
                    .tooltip(t("status.spaceHint", locale))
                    .accessibility_label(t("status.spaceHint", locale))
                    .on_click(cx.listener(Self::on_space_jump)),
            )
            .child(div().flex_1())
            .child(palette_button)
            .child(
                h_flex()
                    .id("header-health")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.toggle_health_popover(window, cx)),
                    )
                    .items_center()
                    .gap_2()
                    .px(px(10.))
                    .h(px(26.))
                    .rounded_full()
                    .border_1()
                    .border_color(theme.border)
                    .bg(if self.health_open {
                        theme.muted
                    } else {
                        theme.secondary
                    })
                    .hover(|this| this.bg(theme.muted))
                    .child(div().size(px(7.)).rounded_full().bg(dot))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme.foreground)
                            .child(SharedString::from(status_text)),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(latency)),
                    ),
            )
            .child(density_button)
            .child(language_button)
            .child(theme_button)
            .child(preferences_button)
            .child(div().w(px(1.)).h(px(20.)).bg(theme.border))
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .size(px(26.))
                            .rounded_full()
                            .bg(theme.accent)
                            .text_color(theme.accent_foreground)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(IconName::CircleUser).size(px(16.))),
                    )
                    .when(!narrow, |row| {
                        row.child(
                            v_flex()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(SharedString::from(
                                            user.as_deref()
                                                .unwrap_or(t("status.notSignedIn", locale)),
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(theme.muted_foreground)
                                        .child(SharedString::from(role)),
                                ),
                        )
                    }),
            )
            .child(
                Button::new("header-logout")
                    .icon(IconName::LogOut)
                    .ghost()
                    .small()
                    .tooltip(t("status.signOut", locale))
                    .accessibility_label(t("status.signOut", locale))
                    .on_click(cx.listener(Self::on_logout)),
            )
    }

    /// Active panel breadcrumb and app version. Connection health, latency and
    /// space stay in the workspace header so the two chrome rows never repeat
    /// the same information.
    fn render_status_bar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = AppState::global(cx).read(cx).locale;
        let theme = cx.theme().clone();
        let active_label: SharedString = t(panel_nav_key(self.active_panel), locale).into();

        StatusBar::new()
            .left(
                h_flex().gap_2().items_center().child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.muted_foreground)
                        .child(active_label),
                ),
            )
            .right(
                div()
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(format!(
                        "v{}",
                        env!("CARGO_PKG_VERSION")
                    ))),
            )
    }

    /// Consume a one-shot panel focus request published through global state
    /// (used by overview shortcuts to reach sibling panels).
    fn apply_panel_request(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let request = AppState::global(cx).read(cx).panel_request.clone();
        let Some(name) = request else {
            return;
        };
        AppState::global(cx).update(cx, |state, cx| {
            state.panel_request = None;
            cx.notify();
        });
        match name.as_ref() {
            "Overview" => {
                self.activate_panel(self.overview.clone(), OverviewPanel::PANEL_NAME, window, cx)
            }
            "Console" => {
                self.activate_panel(self.console.clone(), ConsolePanel::PANEL_NAME, window, cx)
            }
            "Schema" => {
                self.activate_panel(self.schema.clone(), SchemaPanel::PANEL_NAME, window, cx)
            }
            "DataBrowser" => self.activate_panel(
                self.data_browser.clone(),
                DataBrowserPanel::PANEL_NAME,
                window,
                cx,
            ),
            "Graph" => self.activate_panel(self.graph.clone(), GraphPanel::PANEL_NAME, window, cx),
            "Monitoring" => self.activate_panel(
                self.monitoring.clone(),
                MonitoringPanel::PANEL_NAME,
                window,
                cx,
            ),
            _ => {}
        }
    }
}

impl Render for MainWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.apply_panel_request(window, cx);
        let narrow = f32::from(window.viewport_size().width) < WIDE_LAYOUT_MIN_W;
        let collapsed = self.sidebar_collapsed || narrow;
        v_flex()
            .key_context("MainWindow")
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_action(cx.listener(Self::on_close_overlay))
            .on_action(cx.listener(Self::on_quit))
            .on_action(cx.listener(Self::on_theme_light))
            .on_action(cx.listener(Self::on_theme_dark))
            .on_action(cx.listener(Self::on_theme_system))
            .on_action(cx.listener(Self::on_toggle_palette))
            .on_action(cx.listener(Self::on_toggle_shortcut_help))
            .on_action(cx.listener(Self::on_toggle_density))
            .on_action(cx.listener(Self::on_toggle_tray))
            .on_action(cx.listener(Self::on_toggle_close_to_tray))
            .child({
                let content = v_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .child(self.render_header(narrow, cx))
                    .child(div().flex_1().min_h_0().child(self.dock_area.clone()))
                    .child(self.render_status_bar(cx));
                if collapsed {
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .child(self.render_sidebar(collapsed, cx))
                        .child(content)
                        .into_any_element()
                } else {
                    let sidebar_state = self.sidebar_state.clone();
                    let width = self.sidebar_width;
                    let this = cx.entity().downgrade();
                    let sidebar = self.render_sidebar(collapsed, cx);
                    div()
                        .flex_1()
                        .min_h_0()
                        .child(
                            h_resizable("main-sidebar-resize")
                                .with_state(&sidebar_state)
                                .child(
                                    resizable_panel()
                                        .size(px(width))
                                        .size_range(px(SIDEBAR_MIN)..px(SIDEBAR_MAX))
                                        .child(sidebar),
                                )
                                .child(resizable_panel().child(content))
                                .on_resize(move |state, window, cx| {
                                    let width = state
                                        .read(cx)
                                        .sizes()
                                        .first()
                                        .copied()
                                        .unwrap_or(px(SIDEBAR_W));
                                    let width = f32::from(width).clamp(SIDEBAR_MIN, SIDEBAR_MAX);
                                    let _ = this.update(cx, |this, cx| {
                                        if (this.sidebar_width - width).abs() < 0.5 {
                                            return;
                                        }
                                        this.sidebar_width = width;
                                        cx.notify();
                                        this.schedule_sidebar_save(window, cx);
                                    });
                                }),
                        )
                        .into_any_element()
                }
            })
            .when(self.palette_open, |root| {
                root.child(self.render_palette(cx))
            })
            .when(self.shortcut_help_open, |root| {
                root.child(self.render_shortcut_help(cx))
            })
            .when(self.health_open, |root| {
                root.child(self.render_health_popover(cx))
            })
    }
}

/// Message key for a sidebar entry.
fn nav_key(label: &'static str) -> &'static str {
    match label {
        "Overview" => "nav.overview",
        "Console" => "nav.console",
        "Schema" => "nav.schema",
        "Data Browser" => "nav.dataBrowser",
        "Graph" => "nav.graph",
        "Monitoring" => "nav.monitoring",
        "Users" => "nav.users",
        "Batch" => "nav.batch",
        "Transfer" => "nav.transfer",
        "Migration" => "nav.migration",
        "Vector" => "nav.vector",
        "Fulltext" => "nav.fulltext",
        "Sessions" => "nav.sessions",
        "Transactions" => "nav.transactions",
        "Sync" => "nav.sync",
        "Functions" => "nav.functions",
        "Config" => "nav.config",
        other => other,
    }
}

/// Default density for a panel: ops-heavy monitoring and sessions start
/// compact, everything else keeps the comfortable rhythm. Mirrors the web
/// studio's route-based density defaults.
fn default_density_for_panel(panel: &str) -> Density {
    match panel {
        MonitoringPanel::PANEL_NAME | SessionsPanel::PANEL_NAME => Density::Dense,
        _ => Density::Comfortable,
    }
}

/// Message key for a panel's stable dock name, used by the status bar.
fn panel_nav_key(panel: &str) -> &'static str {
    match panel {
        "Overview" => "nav.overview",
        "Console" => "nav.console",
        "Schema" => "nav.schema",
        "Data Browser" => "nav.dataBrowser",
        "Graph" => "nav.graph",
        "Monitoring" => "nav.monitoring",
        "Users" => "nav.users",
        "Batch" => "nav.batch",
        "Transfer" => "nav.transfer",
        "Migration" => "nav.migration",
        "Vector" => "nav.vector",
        "Fulltext" => "nav.fulltext",
        "Sessions" => "nav.sessions",
        "Transactions" => "nav.transactions",
        "Sync" => "nav.sync",
        "Functions" => "nav.functions",
        "Config" => "nav.config",
        _ => "nav.overview",
    }
}

/// One palette row: label, icon and a search keyword.
fn palette_item(
    label: impl Into<SharedString>,
    icon: IconName,
    keyword: &'static str,
) -> CommandItem {
    CommandItem::new()
        .label(label)
        .icon(icon)
        .keywords([keyword])
}

/// Palette jump target: one entry per dock panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaletteTarget {
    Overview,
    Console,
    Schema,
    DataBrowser,
    Graph,
    Monitoring,
    Transactions,
    Sync,
    Functions,
    Config,
    Batch,
    Transfer,
    Users,
    Sessions,
    Migration,
    Vector,
    Fulltext,
}

struct PalettePanel {
    label: SharedString,
    icon: IconName,
    keyword: &'static str,
    target: PaletteTarget,
}

/// Capability-filtered palette targets in display order. Pure so unit
/// tests cover the capability gating without a GPUI context.
fn palette_targets(manage_users: bool, manage_batch: bool) -> Vec<PaletteTarget> {
    use PaletteTarget::*;
    [
        Overview,
        Console,
        Schema,
        DataBrowser,
        Graph,
        Monitoring,
        Transactions,
        Sync,
        Functions,
        Config,
        Batch,
        Transfer,
        Users,
        Sessions,
        Migration,
        Vector,
        Fulltext,
    ]
    .into_iter()
    .filter(|target| match target {
        Users | Sessions => manage_users,
        Batch => manage_batch,
        _ => true,
    })
    .collect()
}

/// Palette panels in display order for the given capabilities. Hidden
/// management panels stay unreachable through the palette, matching
/// the sidebar filtering.
fn palette_panels(manage_users: bool, manage_batch: bool, cx: &App) -> Vec<PalettePanel> {
    palette_targets(manage_users, manage_batch)
        .into_iter()
        .map(|target| {
            let (key, icon, keyword) = match target {
                PaletteTarget::Overview => ("nav.overview", IconName::LayoutDashboard, "overview"),
                PaletteTarget::Console => ("nav.console", IconName::Keyboard, "console"),
                PaletteTarget::Schema => ("nav.schema", IconName::Database, "schema"),
                PaletteTarget::DataBrowser => ("nav.dataBrowser", IconName::Table, "data"),
                PaletteTarget::Graph => ("nav.graph", IconName::Link2, "graph"),
                PaletteTarget::Monitoring => ("nav.monitoring", IconName::ChartLine, "monitoring"),
                PaletteTarget::Transactions => {
                    ("nav.transactions", IconName::Activity, "transactions")
                }
                PaletteTarget::Sync => ("nav.sync", IconName::RefreshCw, "sync"),
                PaletteTarget::Functions => ("nav.functions", IconName::Braces, "functions"),
                PaletteTarget::Config => ("nav.config", IconName::SlidersHorizontal, "config"),
                PaletteTarget::Batch => ("nav.batch", IconName::Package, "batch"),
                PaletteTarget::Transfer => ("nav.transfer", IconName::Repeat, "transfer"),
                PaletteTarget::Users => ("nav.users", IconName::Users, "users"),
                PaletteTarget::Sessions => ("nav.sessions", IconName::PlugZap, "sessions"),
                PaletteTarget::Migration => ("nav.migration", IconName::Route, "migration"),
                PaletteTarget::Vector => ("nav.vector", IconName::MemoryStick, "vector"),
                PaletteTarget::Fulltext => ("nav.fulltext", IconName::Search, "fulltext"),
            };
            PalettePanel {
                label: crate::i18n::t(key, crate::i18n::locale(cx)).into(),
                icon,
                keyword,
                target,
            }
        })
        .collect()
}

// -- Dock layout persistence --------------------------------------------------

/// Versioned wrapper so stale layouts can be detected and reset.
#[derive(Serialize, Deserialize)]
struct LayoutFile {
    version: usize,
    state: DockAreaState,
}

fn save_layout_state(state: &DockAreaState) {
    let file = LayoutFile {
        version: MAIN_DOCK_VERSION,
        state: state.clone(),
    };
    match serde_json::to_string_pretty(&file) {
        Ok(json) => settings::Settings::save_dock_layout(&json),
        Err(err) => log::warn!("failed to serialize dock layout: {err}"),
    }
}

fn load_layout(
    dock_area: &Entity<DockArea>,
    window: &mut Window,
    cx: &mut Context<MainWindow>,
) -> anyhow::Result<()> {
    let raw = settings::Settings::load_dock_layout().context("no dock layout on disk")?;
    let file: LayoutFile = serde_json::from_str(&raw).context("invalid dock layout file")?;
    if file.version != MAIN_DOCK_VERSION {
        anyhow::bail!("dock layout version mismatch");
    }

    dock_area.update(cx, |area, cx| {
        area.load(file.state, window, cx)
            .context("restore dock layout")?;
        for placement in [
            DockPlacement::Left,
            DockPlacement::Bottom,
            DockPlacement::Right,
        ] {
            area.set_dock_collapsible(placement, true, window, cx);
        }
        Ok::<(), anyhow::Error>(())
    })
}

fn reset_default_layout(
    panels: DefaultLayoutPanels,
    dock_area: WeakEntity<DockArea>,
    window: &mut Window,
    cx: &mut App,
) {
    let center = DockLayout::tabs()
        .panel(panels.overview)
        .panel(panels.console)
        .panel(panels.schema)
        .panel(panels.data_browser)
        .panel(panels.graph)
        .panel(panels.monitoring)
        .panel(panels.transactions)
        .panel(panels.sync)
        .panel(panels.functions)
        .panel(panels.config)
        .panel(panels.batch)
        .panel(panels.transfer)
        .panel(panels.users)
        .panel(panels.sessions)
        .panel(panels.migration)
        .panel(panels.vector)
        .panel(panels.fulltext)
        .active_index(0);

    _ = dock_area.update(cx, |area, cx| {
        area.set_center(center, window, cx);
        save_layout_state(&area.dump(cx));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn targets(manage_users: bool, manage_batch: bool) -> Vec<PaletteTarget> {
        palette_targets(manage_users, manage_batch)
    }

    #[test]
    fn admin_sees_every_panel_in_stable_order() {
        let panels = targets(true, true);
        assert_eq!(panels.len(), 17);
        assert_eq!(panels[0], PaletteTarget::Overview);
        assert!(panels.contains(&PaletteTarget::Users));
        assert!(panels.contains(&PaletteTarget::Sessions));
        assert!(panels.contains(&PaletteTarget::Batch));
    }

    #[test]
    fn operator_loses_users_sessions_and_batch() {
        let panels = targets(false, false);
        assert_eq!(panels.len(), 14);
        assert!(!panels.contains(&PaletteTarget::Users));
        assert!(!panels.contains(&PaletteTarget::Sessions));
        assert!(!panels.contains(&PaletteTarget::Batch));
        assert_eq!(panels[0], PaletteTarget::Overview);
    }

    #[test]
    fn default_density_matches_route_defaults() {
        assert_eq!(
            default_density_for_panel(MonitoringPanel::PANEL_NAME),
            Density::Dense
        );
        assert_eq!(
            default_density_for_panel(SessionsPanel::PANEL_NAME),
            Density::Dense
        );
        assert_eq!(
            default_density_for_panel(OverviewPanel::PANEL_NAME),
            Density::Comfortable
        );
        assert_eq!(
            default_density_for_panel(ConsolePanel::PANEL_NAME),
            Density::Comfortable
        );
    }

    #[test]
    fn panel_status_keys_cover_every_panel() {
        assert_eq!(panel_nav_key(OverviewPanel::PANEL_NAME), "nav.overview");
        assert_eq!(
            panel_nav_key(DataBrowserPanel::PANEL_NAME),
            "nav.dataBrowser"
        );
        assert_eq!(panel_nav_key(SessionsPanel::PANEL_NAME), "nav.sessions");
        assert_eq!(panel_nav_key("unknown-panel"), "nav.overview");
    }

    #[test]
    fn sidebar_width_constants_are_ordered() {
        assert!(SIDEBAR_MIN <= SIDEBAR_W);
        assert!(SIDEBAR_W <= SIDEBAR_MAX);
    }
}
