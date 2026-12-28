use gpui_kit::component::{ActiveTheme as _, Theme};
use gpui_kit::{div, px, App, Div, Hsla, ParentElement as _, SharedString, Styled as _};

use crate::design_tokens;

/// Semantic tone shared by pills, status dots and table cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Neutral,
    Info,
    Success,
    Warning,
    Danger,
}

impl Tone {
    /// Pick the tone matching a server-reported status word.
    pub fn from_status(status: &str) -> Self {
        let status = status.trim().to_ascii_lowercase();
        match status.as_str() {
            "ok" | "success" | "succeeded" | "done" | "active" | "connected" | "reachable"
            | "applied" | "enabled" | "healthy" => Self::Success,
            "warn" | "warning" | "degraded" | "pending" | "running" | "in_progress"
            | "unhealthy" => Self::Warning,
            "error" | "failed" | "failure" | "fatal" | "unreachable" | "disabled"
            | "rolled_back" => Self::Danger,
            "info" | "info_only" => Self::Info,
            _ => Self::Neutral,
        }
    }

    fn light_token(self) -> Option<&'static str> {
        match self {
            Tone::Neutral => None,
            Tone::Info => Some("--color-info-light"),
            Tone::Success => Some("--color-success-light"),
            Tone::Warning => Some("--color-warning-light"),
            Tone::Danger => Some("--color-error-light"),
        }
    }

    fn text_token(self) -> Option<&'static str> {
        match self {
            Tone::Warning => Some("--color-warning-text"),
            Tone::Danger => Some("--color-error-text"),
            _ => None,
        }
    }
}

/// Resolve a tone to its saturated colour, used for dots, table cells and KPI
/// values that sit on a plain surface.
pub fn tone_color(theme: &Theme, tone: Tone) -> Hsla {
    match tone {
        Tone::Neutral => theme.muted_foreground,
        Tone::Info => theme.info,
        Tone::Success => theme.success,
        Tone::Warning => theme.warning,
        Tone::Danger => theme.danger,
    }
}

/// Exact light background from the shared token catalogue. The web studio
/// defines dedicated dark-appearance values, so deriving these from the
/// saturated colour with a fixed alpha would be wrong in dark mode.
pub fn tone_background(theme: &Theme, tone: Tone) -> Hsla {
    match tone.light_token() {
        Some(token) => design_tokens::color(token, theme.mode.is_dark()),
        None => theme.muted,
    }
}

/// Foreground colour for text placed on a `tone_background` surface. Warning
/// and danger have dedicated darker text tokens for legibility.
pub fn tone_text(theme: &Theme, tone: Tone) -> Hsla {
    match tone.text_token() {
        Some(token) => design_tokens::color(token, theme.mode.is_dark()),
        None => tone_color(theme, tone),
    }
}

/// Text pill: semantic background with matching text and hairline border.
pub fn pill(text: impl Into<SharedString>, tone: Tone, cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .flex_shrink_0()
        .px(px(crate::metrics::BADGE_PAD_X))
        .py(px(crate::metrics::BADGE_PAD_Y))
        .rounded(px(crate::metrics::BADGE_RADIUS))
        .border_1()
        .border_color(tone_color(theme, tone).opacity(0.4))
        .bg(tone_background(theme, tone))
        .text_size(px(12.))
        .text_color(tone_text(theme, tone))
        .child(text.into())
}
