//! Shared pagination arithmetic and the prev/next pager bar.
//!
//! Views own their page state and fetching; this module only decides how
//! many pages a total makes, where the current page lands, and renders the
//! standard pager row so every list pages the same way.

use gpui_kit::assets::IconName;
use gpui_kit::base::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{h_flex, ActiveTheme as _, Sizable as _};
use gpui_kit::{
    div, AnyElement, ClickEvent, Context, Div, ParentElement as _, SharedString, Styled as _,
    Window,
};

/// Number of pages for a filtered total; never below one so an empty list
/// still renders as page one of one.
pub fn page_count(total: u64, page_size: usize) -> usize {
    let page_size = page_size.max(1) as u64;
    usize::try_from(total.div_ceil(page_size))
        .unwrap_or(usize::MAX)
        .max(1)
}

/// Clamp a requested page into the valid range for the filtered total.
pub fn clamp_page(page: usize, total: u64, page_size: usize) -> usize {
    page.clamp(1, page_count(total, page_size))
}

/// Whether a previous page exists.
pub fn can_prev_page(page: usize) -> bool {
    page > 1
}

/// Whether a next page exists for the filtered total.
pub fn can_next_page(page: usize, total: u64, page_size: usize) -> bool {
    page < page_count(total, page_size)
}

/// Standard pager row: previous button, page label, next button, then an
/// optional trailing action pinned to the right edge.
pub fn pager<V: 'static>(
    prefix: &str,
    label: String,
    can_prev: bool,
    can_next: bool,
    trailing: Option<AnyElement>,
    on_prev: impl Fn(&mut V, &ClickEvent, &mut Window, &mut Context<'_, V>) + 'static,
    on_next: impl Fn(&mut V, &ClickEvent, &mut Window, &mut Context<'_, V>) + 'static,
    cx: &Context<V>,
) -> Div {
    h_flex()
        .flex_shrink_0()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .border_t_1()
        .border_color(cx.theme().border)
        .child(
            Button::new(format!("{prefix}-prev"))
                .icon(IconName::ChevronLeft)
                .xsmall()
                .ghost()
                .disabled(!can_prev)
                .accessibility_label(crate::i18n::t("common.prevPage", crate::i18n::locale(cx)))
                .on_click(cx.listener(on_prev)),
        )
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(SharedString::from(label)),
        )
        .child(
            Button::new(format!("{prefix}-next"))
                .icon(IconName::ChevronRight)
                .xsmall()
                .ghost()
                .disabled(!can_next)
                .accessibility_label(crate::i18n::t("common.nextPage", crate::i18n::locale(cx)))
                .on_click(cx.listener(on_next)),
        )
        .child(div().flex_1())
        .children(trailing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_count_never_below_one() {
        assert_eq!(page_count(0, 20), 1);
        assert_eq!(page_count(1, 20), 1);
        assert_eq!(page_count(20, 20), 1);
        assert_eq!(page_count(21, 20), 2);
        assert_eq!(page_count(100, 20), 5);
    }

    #[test]
    fn clamp_page_bounds() {
        assert_eq!(clamp_page(0, 100, 20), 1);
        assert_eq!(clamp_page(3, 100, 20), 3);
        assert_eq!(clamp_page(9, 100, 20), 5);
        assert_eq!(clamp_page(9, 0, 20), 1);
    }

    #[test]
    fn navigation_edges() {
        assert!(!can_prev_page(1));
        assert!(can_prev_page(2));
        assert!(can_next_page(1, 40, 20));
        assert!(!can_next_page(2, 40, 20));
        assert!(!can_next_page(1, 0, 20));
    }
}
