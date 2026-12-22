use gpui_kit::component::{
    h_flex, notification::Notification, v_flex, ActiveTheme as _, TitleBar, WindowExt as _,
};
use gpui_kit::{
    div, AppContext as _, Context, Entity, FontWeight, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Window,
};

use crate::connection::LoginView;
use crate::i18n::t;
use crate::state::{AppState, ConnectionStatus};
use crate::views::{ChangePasswordView, MainWindow};

/// Window root: swaps between the sign-in screen and the workspace as the
/// global connection status goes live or drops. The title bar stays here so
/// both states keep the same window chrome.
pub struct Shell {
    login: Entity<LoginView>,
    main: Option<Entity<MainWindow>>,
    change_password: Option<Entity<ChangePasswordView>>,
    /// Last console result import generation already switched to; tracks
    /// the global drop box so a send from the console opens the graph.
    last_graph_generation: u64,
    /// Last one-shot notice generation surfaced as a toast.
    last_notice_generation: u64,
}

impl Shell {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let login = cx.new(|cx| LoginView::new(window, cx));
        let state = AppState::global(cx);
        cx.observe_in(&state, window, |this, _, window, cx| this.sync(window, cx))
            .detach();

        let mut shell = Self {
            login,
            main: None,
            change_password: None,
            last_graph_generation: 0,
            last_notice_generation: 0,
        };
        shell.sync(window, cx);
        shell
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (status, generation, notice_generation, notice, must_change_password) = {
            let state = AppState::global(cx).read(cx);
            (
                state.status,
                state.graph_generation,
                state.notice_generation,
                state.notice.clone(),
                state.must_change_password,
            )
        };
        match status {
            ConnectionStatus::Connected | ConnectionStatus::Unhealthy => {
                if must_change_password {
                    self.main = None;
                    if self.change_password.is_none() {
                        self.change_password =
                            Some(cx.new(|cx| ChangePasswordView::new(window, cx)));
                    }
                } else {
                    self.change_password = None;
                    if self.main.is_none() {
                        self.main = Some(cx.new(|cx| MainWindow::new(window, cx)));
                    }
                }
            }
            ConnectionStatus::Disconnected | ConnectionStatus::Connecting => {
                self.main = None;
                self.change_password = None;
            }
        }
        if generation != self.last_graph_generation {
            self.last_graph_generation = generation;
            if let Some(main) = self.main.clone() {
                main.update(cx, |main, cx| main.activate_graph(window, cx));
            }
        }
        if notice_generation != self.last_notice_generation {
            self.last_notice_generation = notice_generation;
            if let Some(message) = notice {
                window.push_notification(Notification::info(message), cx);
            }
        }
        cx.notify();
    }

    fn render_title_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let locale = crate::i18n::locale(cx);
        TitleBar::new().child(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child(SharedString::from("Linkrs")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(SharedString::from(t("common.desktopClient", locale))),
                ),
        )
    }
}

impl Render for Shell {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match (self.change_password.clone(), self.main.clone()) {
            (Some(change), _) => change.into_any_element(),
            (None, Some(main)) => main.into_any_element(),
            (None, None) => self.login.clone().into_any_element(),
        };

        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_title_bar(cx))
            .child(div().flex_1().min_h_0().child(content))
    }
}
