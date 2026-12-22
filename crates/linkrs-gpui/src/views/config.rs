use gpui_kit::assets::IconName;
use gpui_kit::base::dock::PanelEvent;
use gpui_kit::base::Disableable as _;
use gpui_kit::base::Selectable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Sizable as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, App, AppContext as _, Context, Entity, EventEmitter,
    Focusable, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window,
};

use crate::components::{
    card, card_body, card_head, confirm, empty_state, form_row, panel_header, render_json_block,
    selectable_text, skeleton_rows,
};
use crate::services::{config_service, connection_service};
use crate::state::Capability;

/// One editable row in a configuration section draft.
struct DraftRow {
    key: String,
    original: String,
    value: Entity<InputState>,
    error: Option<SharedString>,
}

/// Server configuration panel: full configuration tree, per-key lookup,
/// section-scoped draft editing with bulk save, and resets.
pub struct ConfigPanel {
    config: serde_json::Value,
    section: Entity<InputState>,
    key: Entity<InputState>,
    value: Entity<InputState>,
    loading: bool,
    message: Option<SharedString>,
    error: Option<SharedString>,
    focus_handle: gpui_kit::FocusHandle,
    sections: Vec<String>,
    selected_section: Option<String>,
    draft: Vec<DraftRow>,
}

impl ConfigPanel {
    pub(crate) const PANEL_NAME: &'static str = "Config";

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = crate::state::AppState::global(cx);
        cx.observe(&state, |_, _, cx| cx.notify()).detach();
        let locale = crate::i18n::locale(cx);
        let section = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t("config.section", locale))
        });
        let key = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t("config.keyLabel", locale))
        });
        let value = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::t("config.valueJson", locale))
        });
        let mut panel = Self {
            config: serde_json::Value::Null,
            section,
            key,
            value,
            loading: false,
            message: None,
            error: None,
            focus_handle: cx.focus_handle(),
            sections: Vec::new(),
            selected_section: None,
            draft: Vec::new(),
        };
        panel.reload(window, cx);
        panel
    }

    fn coordinates(&self, cx: &App) -> Option<(String, String)> {
        let section = self.section.read(cx).value().trim().to_string();
        let key = self.key.read(cx).value().trim().to_string();
        if section.is_empty() || key.is_empty() {
            return None;
        }
        Some((section, key))
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        cx.notify();
        let task = config_service::get(cx);
        cx.spawn_in(window, async move |this, window| {
            let outcome = task.await;
            _ = this.update_in(window, |this, window, cx| {
                this.loading = false;
                match outcome {
                    Ok(config) => {
                        this.config = config;
                        this.error = None;
                        this.rebuild_sections(window, cx);
                    }
                    Err(error) => {
                        if connection_service::is_session_expired(&error) {
                            connection_service::invalidate_session(cx);
                        }
                        this.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Rebuild the section list and draft rows from the loaded configuration.
    fn rebuild_sections(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sections = self
            .config
            .as_object()
            .map(|sections| sections.keys().cloned().collect())
            .unwrap_or_default();
        let current = self
            .selected_section
            .clone()
            .filter(|name| self.sections.iter().any(|item| item == name))
            .or_else(|| self.sections.first().cloned());
        if let Some(name) = current {
            self.select_section(name, window, cx);
        } else {
            self.selected_section = None;
            self.draft.clear();
        }
    }

    /// Switch the draft table to one section, creating one input per key.
    fn select_section(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(section) = self.config.get(&name).and_then(|value| value.as_object()) else {
            self.selected_section = None;
            self.draft.clear();
            cx.notify();
            return;
        };
        let entries: Vec<(String, String)> = section
            .iter()
            .map(|(key, value)| {
                let text = match value {
                    serde_json::Value::String(text) => text.clone(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                };
                (key.clone(), text)
            })
            .collect();
        self.selected_section = Some(name);
        self.draft.clear();
        for (key, original) in entries {
            let input = cx.new(|cx| InputState::new(window, cx));
            input.update(cx, |field, cx| {
                field.set_value(original.clone(), window, cx);
            });
            cx.subscribe(&input, |_, _, _: &InputEvent, cx| cx.notify())
                .detach();
            self.draft.push(DraftRow {
                key,
                original,
                value: input,
                error: None,
            });
        }
        cx.notify();
    }

    /// Collect edited rows and send one bulk update request for the section.
    fn save_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(section) = self.selected_section.clone() else {
            return;
        };
        let mut updates = serde_json::Map::new();
        for row in &mut self.draft {
            row.error = None;
            let raw = row.value.read(cx).value().to_string();
            if raw == row.original {
                continue;
            }
            let trimmed = raw.trim();
            let parsed = match serde_json::from_str::<serde_json::Value>(trimmed) {
                Ok(value) => value,
                Err(_) if trimmed.starts_with(['{', '[', '"']) => {
                    row.error =
                        Some(crate::i18n::t("config.invalidJson", crate::i18n::locale(cx)).into());
                    continue;
                }
                Err(_) => serde_json::Value::String(raw.clone()),
            };
            updates.insert(row.key.clone(), parsed);
        }
        if self.draft.iter().any(|row| row.error.is_some()) {
            cx.notify();
            return;
        }
        if updates.is_empty() {
            return;
        }
        let mut payload = serde_json::Map::new();
        payload.insert(section.clone(), serde_json::Value::Object(updates));
        let task = config_service::bulk_update(cx, serde_json::Value::Object(payload));
        cx.spawn_in(window, async move |this, window| {
            let outcome = task.await;
            _ = this.update_in(window, |this, window, cx| {
                match outcome {
                    Ok(config) => {
                        if !config.is_null() {
                            this.config = config;
                        }
                        this.message = Some(
                            crate::i18n::tf(
                                "config.bulkUpdated",
                                crate::i18n::locale(cx),
                                section.clone(),
                            )
                            .into(),
                        );
                        this.error = None;
                        this.rebuild_sections(window, cx);
                    }
                    Err(error) => {
                        if connection_service::is_session_expired(&error) {
                            connection_service::invalidate_session(cx);
                        }
                        this.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Reset one row's key on the server and refresh the draft.
    fn reset_row(&mut self, key: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(section) = self.selected_section.clone() else {
            return;
        };
        let task = config_service::reset(cx, &section, &key);
        cx.spawn_in(window, async move |this, window| {
            let outcome = task.await;
            _ = this.update_in(window, |this, window, cx| {
                match outcome {
                    Ok(config) => {
                        this.config = config;
                        this.error = None;
                        this.rebuild_sections(window, cx);
                    }
                    Err(error) => {
                        if connection_service::is_session_expired(&error) {
                            connection_service::invalidate_session(cx);
                        }
                        this.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn lookup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((section, key)) = self.coordinates(cx) else {
            self.error =
                Some(crate::i18n::t("config.sectionKeyRequired", crate::i18n::locale(cx)).into());
            cx.notify();
            return;
        };
        let task = config_service::get_key(cx, &section, &key);
        cx.spawn_in(window, async move |this, window| {
            let outcome = task.await;
            _ = this.update_in(window, |this, _, cx| {
                match outcome {
                    Ok(value) => {
                        this.config = value;
                        this.error = None;
                    }
                    Err(error) => {
                        if connection_service::is_session_expired(&error) {
                            connection_service::invalidate_session(cx);
                        }
                        this.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((section, key)) = self.coordinates(cx) else {
            self.error =
                Some(crate::i18n::t("config.sectionKeyRequired", crate::i18n::locale(cx)).into());
            cx.notify();
            return;
        };
        let raw = self.value.read(cx).value().to_string();
        let value: serde_json::Value =
            serde_json::from_str(raw.trim()).unwrap_or_else(|_| serde_json::Value::String(raw));
        let task = config_service::update(cx, &section, &key, value);
        cx.spawn_in(window, async move |this, window| {
            let outcome = task.await;
            _ = this.update_in(window, |this, _, cx| {
                match outcome {
                    Ok(value) => {
                        this.config = value;
                        this.message = Some(
                            crate::i18n::tf(
                                "config.updated",
                                crate::i18n::locale(cx),
                                format!("{section}.{key}"),
                            )
                            .into(),
                        );
                        this.error = None;
                    }
                    Err(error) => {
                        if connection_service::is_session_expired(&error) {
                            connection_service::invalidate_session(cx);
                        }
                        this.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((section, key)) = self.coordinates(cx) else {
            self.error =
                Some(crate::i18n::t("config.sectionKeyRequired", crate::i18n::locale(cx)).into());
            cx.notify();
            return;
        };
        let task = config_service::reset(cx, &section, &key);
        cx.spawn_in(window, async move |this, window| {
            let outcome = task.await;
            _ = this.update_in(window, |this, _, cx| {
                match outcome {
                    Ok(value) => {
                        this.config = value;
                        this.message = Some(
                            crate::i18n::tf(
                                "config.resetDone",
                                crate::i18n::locale(cx),
                                format!("{section}.{key}"),
                            )
                            .into(),
                        );
                        this.error = None;
                    }
                    Err(error) => {
                        if connection_service::is_session_expired(&error) {
                            connection_service::invalidate_session(cx);
                        }
                        this.error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Focusable for ConfigPanel {
    fn focus_handle(&self, _cx: &App) -> gpui_kit::FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for ConfigPanel {}

impl gpui_kit::base::dock::Panel for ConfigPanel {
    fn panel_name(&self) -> &'static str {
        Self::PANEL_NAME
    }
}

impl gpui_kit::component::dock::Panel for ConfigPanel {
    fn tab_name(&self, cx: &App) -> Option<SharedString> {
        Some(crate::i18n::t("nav.config", crate::i18n::locale(cx)).into())
    }
}

impl Render for ConfigPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let can_manage_config = crate::state::AppState::global(cx)
            .read(cx)
            .can(Capability::ManageConfig);

        v_flex()
            .id("config-panel")
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(panel_header(
                SharedString::from(crate::i18n::t("nav.config", crate::i18n::locale(cx))),
                None,
                Some(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("config-reload")
                                .icon(IconName::RefreshCw)
                                .small()
                                .ghost()
                                .disabled(self.loading)
                                .accessibility_label(crate::i18n::t(
                                    "common.refresh",
                                    crate::i18n::locale(cx),
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reload(window, cx);
                                })),
                        )
                        .child(
                            Button::new("config-lookup")
                                .label(crate::i18n::t("config.lookup", crate::i18n::locale(cx)))
                                .icon(IconName::Search)
                                .small()
                                .ghost()
                                .disabled(self.loading)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.lookup(window, cx);
                                })),
                        )
                        .child(
                            Button::new("config-apply")
                                .label(crate::i18n::t("config.update", crate::i18n::locale(cx)))
                                .icon(IconName::Check)
                                .small()
                                .ghost()
                                .disabled(self.loading || !can_manage_config)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.apply(window, cx);
                                })),
                        )
                        .child(
                            Button::new("config-reset")
                                .label(crate::i18n::t("config.reset", crate::i18n::locale(cx)))
                                .icon(IconName::RotateCcw)
                                .small()
                                .ghost()
                                .disabled(self.loading || !can_manage_config)
                                .on_click(cx.listener(|_, _, window, cx| {
                                    let view = cx.entity();
                                    let locale = crate::i18n::locale(cx);
                                    let confirm_label =
                                        crate::i18n::t("config.reset", locale).to_string();
                                    let title =
                                        crate::i18n::t("config.resetTitle", locale).to_string();
                                    let description =
                                        crate::i18n::t("config.resetConfirm", locale).to_string();
                                    confirm(
                                        window,
                                        cx,
                                        title,
                                        description,
                                        confirm_label,
                                        true,
                                        move |window, cx| {
                                            view.update(cx, |this, cx| this.reset(window, cx));
                                        },
                                    );
                                })),
                        )
                        .into_any_element(),
                ),
                cx,
            ))
            .when_some(self.error.clone(), |panel, message| {
                panel.child(div().px(px(20.)).py(px(8.)).child(
                    gpui_kit::component::alert::Alert::error("config-error", message).small(),
                ))
            })
            .when_some(self.message.clone(), |panel, message| {
                panel.child(
                    h_flex().flex_shrink_0().px_2().py_1().child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(selectable_text(message)),
                    ),
                )
            })
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_1()
                    .items_center()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(form_row(
                        crate::i18n::t("config.section", crate::i18n::locale(cx)),
                        self.section.clone(),
                        cx,
                    ))
                    .child(form_row(
                        crate::i18n::t("config.keyLabel", crate::i18n::locale(cx)),
                        self.key.clone(),
                        cx,
                    ))
                    .child(form_row(
                        crate::i18n::t("config.valueJson", crate::i18n::locale(cx)),
                        self.value.clone(),
                        cx,
                    )),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .when(self.sections.is_empty(), |area| {
                        area.child(
                            v_flex()
                                .flex_1()
                                .min_h_0()
                                .px_2()
                                .py_1()
                                .when(self.loading, |inner| inner.child(skeleton_rows(6, cx)))
                                .when(!self.loading, |inner| {
                                    inner.child(render_json_block(&self.config, cx)).when(
                                        self.config.is_null(),
                                        |inner| {
                                            inner.child(empty_state(
                                                IconName::Inbox,
                                                crate::i18n::t(
                                                    "config.noConfig",
                                                    crate::i18n::locale(cx),
                                                ),
                                                Some(
                                                    crate::i18n::t(
                                                        "config.noConfigHint",
                                                        crate::i18n::locale(cx),
                                                    )
                                                    .into(),
                                                ),
                                                cx,
                                            ))
                                        },
                                    )
                                }),
                        )
                    })
                    .when(!self.sections.is_empty(), |area| {
                        let locale = crate::i18n::locale(cx);
                        let dirty = self.draft.iter().any(|row| {
                            row.value.read(cx).value().as_ref() != row.original.as_str()
                        });
                        let section_title = self.selected_section.clone().unwrap_or_default();
                        area.child(
                            div()
                                .id("config-section-nav")
                                .flex()
                                .flex_col()
                                .w(px(200.))
                                .flex_shrink_0()
                                .h_full()
                                .overflow_y_scroll()
                                .border_r_1()
                                .border_color(theme.border)
                                .py_1()
                                .children(self.sections.iter().enumerate().map(|(ix, name)| {
                                    Button::new(("config-section", ix))
                                        .label(name.clone())
                                        .ghost()
                                        .small()
                                        .w_full()
                                        .selected(
                                            self.selected_section.as_deref() == Some(name.as_str()),
                                        )
                                        .on_click(cx.listener({
                                            let name = name.clone();
                                            move |this, _, window, cx| {
                                                this.select_section(name.clone(), window, cx);
                                            }
                                        }))
                                })),
                        )
                        .child(
                            v_flex().flex_1().min_w_0().h_full().px_2().py_2().child(
                                card(cx)
                                    .w_full()
                                    .child(card_head(
                                        SharedString::from(section_title),
                                        Some(
                                            Button::new("config-bulk-save")
                                                .label(crate::i18n::t("config.saveSection", locale))
                                                .icon(IconName::Check)
                                                .small()
                                                .ghost()
                                                .disabled(
                                                    self.loading || !can_manage_config || !dirty,
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.save_draft(window, cx);
                                                }))
                                                .into_any_element(),
                                        ),
                                        cx,
                                    ))
                                    .child(card_body(
                                        crate::settings::global(cx).density.is_dense(),
                                    ))
                                    .when(self.draft.is_empty(), |card| {
                                        card.child(
                                            div()
                                                .p_4()
                                                .text_sm()
                                                .text_color(theme.muted_foreground)
                                                .child(crate::i18n::t(
                                                    "config.sectionEmpty",
                                                    locale,
                                                )),
                                        )
                                    })
                                    .when(!self.draft.is_empty(), |card| {
                                        card.child(
                                            v_flex()
                                                .w_full()
                                                .gap_1()
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .pb_1()
                                                        .border_b_1()
                                                        .border_color(theme.border)
                                                        .child(
                                                            div()
                                                                .w(px(220.))
                                                                .flex_shrink_0()
                                                                .text_xs()
                                                                .text_color(theme.muted_foreground)
                                                                .child(crate::i18n::t(
                                                                    "config.keyLabel",
                                                                    locale,
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .text_xs()
                                                                .text_color(theme.muted_foreground)
                                                                .child(crate::i18n::t(
                                                                    "config.valueJson",
                                                                    locale,
                                                                )),
                                                        ),
                                                )
                                                .children(self.draft.iter().enumerate().map(
                                                    |(ix, row)| {
                                                        let key = row.key.clone();
                                                        h_flex()
                                                            .w_full()
                                                            .items_center()
                                                            .gap_2()
                                                            .py_1()
                                                            .child(
                                                                div()
                                                                    .w(px(220.))
                                                                    .flex_shrink_0()
                                                                    .text_sm()
                                                                    .child(selectable_text(
                                                                        row.key.clone(),
                                                                    )),
                                                            )
                                                            .child(div().flex_1().min_w_0().child(
                                                                Input::new(&row.value).w_full(),
                                                            ))
                                                            .when_some(
                                                                row.error.clone(),
                                                                |line, message| {
                                                                    line.child(
                                                                        div()
                                                                            .text_xs()
                                                                            .text_color(
                                                                                theme.danger,
                                                                            )
                                                                            .child(message),
                                                                    )
                                                                },
                                                            )
                                                            .child(
                                                                Button::new((
                                                                    "config-row-reset",
                                                                    ix,
                                                                ))
                                                                .icon(IconName::RotateCcw)
                                                                .xsmall()
                                                                .ghost()
                                                                .disabled(!can_manage_config)
                                                                .accessibility_label(
                                                                    crate::i18n::t(
                                                                        "common.reset",
                                                                        crate::i18n::locale(cx),
                                                                    ),
                                                                )
                                                                .on_click(cx.listener(
                                                                    move |this, _, window, cx| {
                                                                        this.reset_row(
                                                                            key.clone(),
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    },
                                                                )),
                                                            )
                                                    },
                                                )),
                                        )
                                    }),
                            ),
                        )
                    }),
            )
    }
}
