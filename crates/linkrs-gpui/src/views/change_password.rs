use gpui_kit::base::Disableable as _;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputState},
    notification::Notification,
    v_flex, ActiveTheme as _, Sizable as _, WindowExt as _,
};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, App, AppContext as _, Context, Entity, Focusable,
    FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Window,
};

use crate::i18n::t;
use crate::services::{connection_service, user_service};
use crate::state::AppState;

/// Mandatory password change gate shown after sign-in when the server flags
/// the account, so the workspace is not reachable until the password rotates.
pub struct ChangePasswordView {
    old_password: Entity<InputState>,
    new_password: Entity<InputState>,
    confirm_password: Entity<InputState>,
    focus_handle: gpui_kit::FocusHandle,
    busy: bool,
    message: Option<SharedString>,
}

impl ChangePasswordView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let old_password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let new_password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let confirm_password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let view = Self {
            old_password,
            new_password,
            confirm_password,
            focus_handle: cx.focus_handle(),
            busy: false,
            message: None,
        };
        cx.observe(&AppState::global(cx), |_, _, cx| cx.notify())
            .detach();
        view
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let locale = AppState::global(cx).read(cx).locale;
        let old_password = self.old_password.read(cx).value().to_string();
        let new_password = self.new_password.read(cx).value().to_string();
        let confirm_password = self.confirm_password.read(cx).value().to_string();
        if old_password.is_empty() || new_password.is_empty() || confirm_password.is_empty() {
            self.message = Some(t("passwordChange.required", locale).into());
            cx.notify();
            return;
        }
        if new_password != confirm_password {
            self.message = Some(t("passwordChange.mismatch", locale).into());
            cx.notify();
            return;
        }
        self.busy = true;
        self.message = None;
        cx.notify();
        let task = user_service::change_own_password(cx, &old_password, &new_password);
        cx.spawn_in(window, async move |this, window| {
            let outcome = task.await;
            _ = this.update_in(window, |this, window, cx| {
                this.busy = false;
                match outcome {
                    Ok(()) => {
                        this.old_password
                            .update(cx, |field, cx| field.set_value("", window, cx));
                        this.new_password
                            .update(cx, |field, cx| field.set_value("", window, cx));
                        this.confirm_password
                            .update(cx, |field, cx| field.set_value("", window, cx));
                        AppState::global(cx).update(cx, |state, cx| {
                            state.clear_must_change_password(cx);
                        });
                        let locale = AppState::global(cx).read(cx).locale;
                        window.push_notification(
                            Notification::success(t("passwordChange.success", locale)),
                            cx,
                        );
                    }
                    Err(error) => {
                        if connection_service::is_session_expired(&error) {
                            connection_service::invalidate_session(cx);
                        }
                        this.message = Some(error.to_string().into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn sign_out(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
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

    fn form_row(
        &self,
        label: &'static str,
        field: Entity<InputState>,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        v_flex()
            .gap_1()
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(cx.theme().muted_foreground)
                    .child(label),
            )
            .child(Input::new(&field).w_full())
    }
}

impl Focusable for ChangePasswordView {
    fn focus_handle(&self, _cx: &App) -> gpui_kit::FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ChangePasswordView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let locale = AppState::global(cx).read(cx).locale;
        div()
            .id("change-password-view")
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                v_flex()
                    .w(px(380.))
                    .gap_4()
                    .p(px(32.))
                    .rounded(cx.theme().radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .shadow_lg()
                    .child(
                        v_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(px(20.))
                                    .font_weight(FontWeight::BOLD)
                                    .child(t("passwordChange.title", locale)),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.muted_foreground)
                                    .child(t("passwordChange.subtitle", locale)),
                            ),
                    )
                    .child(self.form_row(
                        t("passwordChange.old", locale),
                        self.old_password.clone(),
                        cx,
                    ))
                    .child(self.form_row(
                        t("passwordChange.new", locale),
                        self.new_password.clone(),
                        cx,
                    ))
                    .child(self.form_row(
                        t("passwordChange.confirm", locale),
                        self.confirm_password.clone(),
                        cx,
                    ))
                    .when_some(self.message.clone(), |card, message| {
                        card.child(div().text_sm().text_color(theme.danger).child(message))
                    })
                    .child(
                        Button::new("change-password-submit")
                            .label(if self.busy {
                                t("passwordChange.submitting", locale)
                            } else {
                                t("passwordChange.submit", locale)
                            })
                            .primary()
                            .w_full()
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    )
                    .child(
                        h_flex().items_center().justify_between().child(
                            Button::new("change-password-sign-out")
                                .label(t("passwordChange.signOut", locale))
                                .xsmall()
                                .ghost()
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.sign_out(window, cx)),
                                ),
                        ),
                    ),
            )
    }
}
