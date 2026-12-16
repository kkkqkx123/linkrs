#![allow(unused_imports)]
#![allow(dead_code)]

//! Shared presentation primitives.
//!
//! These wrap gpui-kit components so every panel keeps one card style, one
//! table style and one status vocabulary. Panels should not hand-assemble
//! containers or semantic colours.

mod card;
mod data_view;
mod kpi;
mod loading;
mod overlay;
mod page;
mod pagination;
mod pill;
mod table;

use gpui_kit::base::SelectableText;
use gpui_kit::{ElementId, SharedString};

/// Content text that participates in window text selection.
///
/// The parent element carries font, size and colour; this only registers
/// the run for selection and copy. The element id is taken from the caller
/// location, so a one-off call site gets a stable identity without naming
/// one.
#[track_caller]
pub fn selectable_text(text: impl Into<SharedString>) -> SelectableText {
    SelectableText::new(
        ElementId::CodeLocation(*std::panic::Location::caller()),
        text,
    )
}

/// Content text for loop-rendered runs (table cells, key/value rows),
/// where the caller supplies the per-item identity.
pub fn selectable_text_with_id(id: ElementId, text: impl Into<SharedString>) -> SelectableText {
    SelectableText::new(id, text)
}

pub use card::*;
pub use data_view::*;
pub use kpi::*;
pub use loading::*;
pub use overlay::*;
pub use page::*;
pub use pagination::*;
pub use pill::*;
pub use table::*;
