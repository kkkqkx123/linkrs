use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _};
use gpui_kit::{
    div, px, AnyElement, App, Div, FontWeight, InteractiveElement as _, ParentElement as _,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
};

use crate::metrics::{CONTENT_MAX_W, PAGE_PAD_X, PAGE_PAD_Y};

/// Panel header: 16px title, optional subtitle and trailing actions.
pub fn panel_header(
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    actions: Option<AnyElement>,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let mut titles = v_flex().gap_0p5().min_w_0().child(
        div()
            .text_size(px(24.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.foreground)
            .child(title.into()),
    );
    if let Some(subtitle) = subtitle {
        titles = titles.child(
            div()
                .text_size(px(12.))
                .text_color(theme.muted_foreground)
                .child(subtitle),
        );
    }

    h_flex()
        .h(px(52.))
        .w_full()
        .flex_shrink_0()
        .items_center()
        .justify_between()
        .gap_3()
        .px(px(PAGE_PAD_X))
        .child(titles)
        .children(actions)
}

/// Scrollable panel body with the page padding. Doc-style panels pass their
/// content through [`page_column`] so wide windows keep a centered reading
/// column instead of stretching cards across the whole viewport.
pub fn page_body(id: &'static str, _cx: &App) -> Stateful<Div> {
    div()
        .id(id)
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .overflow_y_scroll()
        .px(px(PAGE_PAD_X))
        .py(px(PAGE_PAD_Y))
}

/// Content column capped at [`CONTENT_MAX_W`], centered by [`page_body`].
pub fn page_column() -> Div {
    div().w_full().max_w(px(CONTENT_MAX_W)).flex_shrink_0()
}
