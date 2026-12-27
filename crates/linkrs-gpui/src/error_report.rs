//! Uniform error description and toast reporting for the desktop client.
//!
//! Views never render raw backend or transport text directly: every failure
//! goes through [`describe_error`] so structured backend codes map onto the
//! localized catalogue and any leftover detail stays bounded. Session
//! lifecycle transitions (expired sessions, mandatory password changes) are
//! applied in one place by [`handle_session_error`].

use gpui_kit::component::{notification::Notification, WindowExt as _};
use gpui_kit::{App, Context, SharedString, Task, Window};
use linkrs_client::{ClientError, GrpcErrorCode};

use crate::i18n::t;
use crate::services::connection_service;
use crate::settings::Locale;
use crate::state::AppState;

/// Maximum characters kept from backend or transport detail text.
const MAX_DETAIL_CHARS: usize = 300;

/// Marker type used as the notification id namespace for error toasts so a
/// repeat push with the same failure code replaces the previous toast.
pub struct ErrorNotice;

/// Bound raw detail text to [`MAX_DETAIL_CHARS`] characters, appending an
/// ellipsis when truncated. Counts characters, not bytes, so multi-byte text
/// never splits mid-glyph.
pub fn bounded_detail(detail: &str) -> SharedString {
    if detail.chars().count() <= MAX_DETAIL_CHARS {
        return detail.to_string().into();
    }
    let mut out: String = detail.chars().take(MAX_DETAIL_CHARS).collect();
    out.push_str("...");
    out.into()
}

/// Localized text for a known backend error code.
fn code_text(code: &str, locale: Locale) -> Option<SharedString> {
    let key: &'static str = match code {
        "unauthenticated" | "UNAUTHORIZED" | "NO_SESSION" => "error.sessionExpired",
        "account_locked" => "error.accountLocked",
        "password_change_required" => "error.passwordChangeRequired",
        "NOT_FOUND" => "error.notFound",
        "BAD_REQUEST" | "INVALID_VALUE" => "error.badRequest",
        "INTERNAL_ERROR" => "error.internalError",
        "QUERY_ERROR" | "EXECUTION_ERROR" | "MISSING_RESULT" | "EMPTY_QUERY" => "error.queryFailed",
        "QUERY_CANCELLED" | "STREAM_CANCELLED" => "error.cancelled",
        "STREAM_INTERRUPTED"
        | "STREAM_UNAVAILABLE"
        | "STREAM_CONNECTION_ERROR"
        | "STREAM_ERROR" => "error.streamInterrupted",
        "NETWORK_ERROR" => "error.network",
        "INVALID_JSON" | "MISSING_DATA" => "error.invalidResponse",
        "NOT_ELIGIBLE" => "error.forbidden",
        _ => return None,
    };
    Some(t(key, locale).into())
}

/// Localized text for the generic HTTP status table used by backend
/// middleware that returns a plain-text error without a structured code.
fn status_text(status: u16, locale: Locale) -> Option<SharedString> {
    let key: &'static str = match status {
        400 => "error.badRequest",
        401 => "error.sessionExpired",
        403 => "error.forbidden",
        404 => "error.notFound",
        409 => "error.conflict",
        500..=599 => "error.internalError",
        _ => return None,
    };
    Some(t(key, locale).into())
}

/// Translate a client failure into a user-facing sentence. Structured codes
/// win over status fallbacks; unmapped failures keep a bounded raw detail so
/// diagnostics stay visible without unbounded English text.
pub fn describe_error(error: &ClientError, locale: Locale) -> SharedString {
    match error {
        ClientError::QueryCancelled => return t("error.cancelled", locale).into(),
        ClientError::NotConnected => return t("error.notConnected", locale).into(),
        ClientError::NoSpaceSelected => return t("error.noSpace", locale).into(),
        ClientError::AuthError(_) => return t("error.sessionExpired", locale).into(),
        ClientError::ConnectionError(_) | ClientError::HttpError(_) => {
            return t("error.network", locale).into()
        }
        ClientError::Http {
            status,
            code,
            message,
        } => {
            if let Some(code) = code.as_deref() {
                if let Some(text) = code_text(code, locale) {
                    return text;
                }
            }
            if let Some(text) = status_text(*status, locale) {
                return text;
            }
            return bounded_detail(message);
        }
        ClientError::StreamError { code, .. } => {
            if let Some(text) = code_text(code, locale) {
                return text;
            }
            return bounded_detail(&error.to_string());
        }
        ClientError::GrpcError { code, .. } => match code {
            GrpcErrorCode::Unauthenticated => return t("error.sessionExpired", locale).into(),
            GrpcErrorCode::PermissionDenied => return t("error.forbidden", locale).into(),
            GrpcErrorCode::NotFound => return t("error.notFound", locale).into(),
            GrpcErrorCode::InvalidArgument => return t("error.badRequest", locale).into(),
            GrpcErrorCode::Cancelled => return t("error.cancelled", locale).into(),
            GrpcErrorCode::Unavailable | GrpcErrorCode::DeadlineExceeded => {
                return t("error.network", locale).into()
            }
            _ => {}
        },
        _ => {}
    }
    bounded_detail(&error.to_string())
}

/// Coarse failure category used to deduplicate error toasts.
fn error_kind(error: &ClientError) -> &'static str {
    match error {
        ClientError::ConnectionError(_) => "connection",
        ClientError::AuthError(_) => "auth",
        ClientError::QueryError(_) => "query",
        ClientError::QueryCancelled => "cancelled",
        ClientError::SessionError(_) => "session",
        ClientError::TransactionError(_) => "transaction",
        ClientError::IoError(_) => "io",
        ClientError::HttpError(_) => "http-transport",
        ClientError::Http { .. } => "http",
        ClientError::StreamError { .. } => "stream",
        ClientError::GrpcError { .. } => "grpc",
        ClientError::ConfigError(_) => "config",
        ClientError::CommandError(_) => "command",
        ClientError::NotConnected => "not-connected",
        ClientError::NoSpaceSelected => "no-space",
        ClientError::UnknownCommand(_) => "unknown-command",
        ClientError::ScriptNotFound(_) => "script-not-found",
        ClientError::TransactionAlreadyActive => "transaction-active",
        ClientError::NoActiveTransaction => "no-transaction",
        ClientError::SavepointNotFound(_) => "savepoint",
        ClientError::TransactionTimeout => "transaction-timeout",
        ClientError::TransactionFailed(_) => "transaction-failed",
        ClientError::CannotChangeAutocommit => "autocommit",
        ClientError::InvalidValue(_) => "invalid-value",
        ClientError::ImportError(_) => "import",
        ClientError::ExportError(_) => "export",
        ClientError::Embedded(_) => "embedded",
        ClientError::AnyhowError(_) => "anyhow",
        ClientError::Other(_) => "other",
    }
}

/// Stable notification key so repeating the same failure replaces the
/// existing toast instead of stacking duplicates.
fn notice_key(error: &ClientError) -> SharedString {
    match error {
        ClientError::Http { status, code, .. } => match code {
            Some(code) => format!("http:{status}:{code}"),
            None => format!("http:{status}"),
        },
        ClientError::StreamError { code, .. } => format!("stream:{code}"),
        ClientError::GrpcError { code, .. } => format!("grpc:{code:?}"),
        other => format!("kind:{}", error_kind(other)),
    }
    .into()
}

/// Apply the session side effects of an error and report whether it was
/// consumed by a lifecycle transition. Session expiry triggers the shared
/// silent re-login flow; a mandatory password change switches the shell to
/// the change-password view without dropping the session.
pub fn handle_session_error(error: &ClientError, cx: &mut App) -> bool {
    if connection_service::is_session_expired(error) {
        connection_service::invalidate_session(cx);
        return true;
    }
    if connection_service::is_password_change_required(error) {
        AppState::global(cx).update(cx, |state, cx| state.set_must_change_password(cx));
        return true;
    }
    false
}

/// Describe an error shown in an inline error slot, applying the session
/// side effects first so every view stays consistent.
pub fn inline_error(error: &ClientError, cx: &mut App) -> SharedString {
    handle_session_error(error, cx);
    describe_error(error, crate::i18n::locale(cx))
}

/// Store an error description in a view's inline error slot. Cancelled
/// requests keep the slot untouched, session transitions apply their side
/// effects, and the slot always receives a localized, bounded message.
pub fn set_inline_error(slot: &mut Option<SharedString>, error: &ClientError, cx: &mut App) {
    if matches!(error, ClientError::QueryCancelled) {
        return;
    }
    handle_session_error(error, cx);
    *slot = Some(describe_error(error, crate::i18n::locale(cx)));
}

/// Build an error toast without session side effects, used by the sign-in
/// view where an authentication failure is a bad credential rather than an
/// expired session.
pub fn error_notification(
    error: &ClientError,
    title: impl Into<SharedString>,
    locale: Locale,
) -> Notification {
    Notification::error(describe_error(error, locale))
        .title(title)
        .id1::<ErrorNotice>(notice_key(error))
}

/// Show a deduplicated error toast. Cancelled requests stay silent and
/// session transitions are handled without a toast because the re-login
/// flow already communicates the outcome.
pub fn report_error(
    error: &ClientError,
    title: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) {
    if matches!(error, ClientError::QueryCancelled) {
        return;
    }
    if handle_session_error(error, cx) {
        return;
    }
    let locale = crate::i18n::locale(cx);
    window.push_notification(error_notification(error, title, locale), cx);
}

/// Show a deduplicated toast for a non-client failure such as a local file
/// or JSON parse error, bounded to the same detail limit as client errors.
pub fn report_plain_error(
    detail: &str,
    title: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) {
    let message = bounded_detail(detail);
    window.push_notification(
        Notification::error(message.clone())
            .title(title)
            .id1::<ErrorNotice>(message),
        cx,
    );
}

/// Spawn an async service task and run `on_done` on the UI thread once it
/// completes. This centralizes the `spawn`/`update`/`detach` boilerplate that
/// view refresh and action handlers otherwise repeat, so loading flags,
/// `cx.notify()` calls and inline error reporting stay consistent.
pub fn spawn_into<T, V, F>(
    cx: &mut Context<V>,
    task: Task<Result<T, ClientError>>,
    on_done: F,
) where
    T: 'static,
    V: 'static,
    F: FnOnce(&mut V, Result<T, ClientError>, &mut Context<V>) + 'static,
{
    cx.spawn(async move |this, cx| {
        let outcome = task.await;
        this.update(cx, |this, cx| on_done(this, outcome, cx)).ok();
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_structured_auth_codes() {
        let locked = ClientError::http_coded(403, "account_locked", "account alice is locked");
        assert_eq!(
            describe_error(&locked, Locale::En),
            t("error.accountLocked", Locale::En)
        );
        let expired = ClientError::http_coded(401, "unauthenticated", "session not found");
        assert_eq!(
            describe_error(&expired, Locale::En),
            t("error.sessionExpired", Locale::En)
        );
        let change = ClientError::http_coded(403, "password_change_required", "rotate password");
        assert_eq!(
            describe_error(&change, Locale::En),
            t("error.passwordChangeRequired", Locale::En)
        );
    }

    #[test]
    fn localizes_chinese_codes() {
        let locked = ClientError::http_coded(403, "account_locked", "account alice is locked");
        let text = describe_error(&locked, Locale::Zh);
        assert_ne!(text.as_ref(), "account alice is locked");
        assert!(text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)));
    }

    #[test]
    fn falls_back_to_bounded_detail() {
        let long = ClientError::http(418, "x".repeat(500));
        assert_eq!(describe_error(&long, Locale::En).chars().count(), 303);
        let wide = ClientError::Other("汉".repeat(400));
        assert_eq!(describe_error(&wide, Locale::En).chars().count(), 303);
        let server = ClientError::http(503, "unavailable");
        assert_eq!(
            describe_error(&server, Locale::En),
            t("error.internalError", Locale::En)
        );
    }

    #[test]
    fn status_table_covers_plain_errors() {
        let not_found = ClientError::http(404, "Space 'demo' not found");
        assert_eq!(
            describe_error(&not_found, Locale::En),
            t("error.notFound", Locale::En)
        );
    }

    #[test]
    fn distinguishes_notification_keys() {
        let first = ClientError::http_coded(403, "account_locked", "locked");
        let second = ClientError::http_coded(404, "NOT_FOUND", "missing");
        let repeated = ClientError::http_coded(403, "account_locked", "locked again");
        assert_ne!(notice_key(&first), notice_key(&second));
        assert_eq!(notice_key(&first), notice_key(&repeated));
    }
}
