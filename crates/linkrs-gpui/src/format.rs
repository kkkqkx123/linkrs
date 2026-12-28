//! Locale-aware number and unit formatting shared by desktop views.
//!
//! The web studio routes these conversions through `metricsFormat.ts`; keeping
//! the same rules here makes KPI tiles and monitoring summaries match across
//! clients instead of emitting raw `format!` fragments.

use crate::i18n::{t, tf};
use crate::settings::Locale;

/// Format a finite number with grouped thousands and fixed decimals.
/// Missing or non-finite values render as `empty`.
pub fn number(value: Option<f64>, digits: usize, empty: &str) -> String {
    let Some(number) = value.filter(|value| value.is_finite()) else {
        return empty.to_string();
    };
    group_decimal(number, digits)
}

/// Format an integer count with grouped thousands. Non-integers keep two
/// decimals, matching the web `formatCount` helper.
pub fn count(value: Option<f64>, empty: &str) -> String {
    let Some(number) = value.filter(|value| value.is_finite()) else {
        return empty.to_string();
    };
    if number.fract() == 0.0 {
        group_decimal(number, 0)
    } else {
        group_decimal(number, 2)
    }
}

/// Format a byte count using the same tiers and precision as the web studio
/// (`KB/MB/GB/TB/PB`, 1024-based).
pub fn bytes(value: Option<f64>, empty: &str) -> String {
    let Some(number) = value.filter(|value| value.is_finite()) else {
        return empty.to_string();
    };
    if number <= 0.0 {
        return "0 B".to_string();
    }
    let units = ["B", "KB", "MB", "GB", "TB", "PB"];
    let tier = ((number.ln() / 1024_f64.ln()).floor() as usize).min(units.len() - 1);
    let scaled = number / 1024_f64.powi(tier as i32);
    let label = if scaled >= 100.0 {
        format!("{scaled:.0}")
    } else if scaled >= 10.0 {
        format!("{scaled:.1}")
    } else {
        format!("{scaled:.2}")
    };
    format!("{label} {}", units[tier])
}

/// Format a percentage value already expressed in percent units, without the
/// space before `%` so it matches the web `formatPercent` output.
pub fn percent(value: Option<f64>, digits: usize, empty: &str) -> String {
    match value.filter(|value| value.is_finite()) {
        Some(number) => format!("{}%", group_decimal(number, digits)),
        None => empty.to_string(),
    }
}

/// Human-readable uptime using localized unit templates.
pub fn uptime(secs: Option<f64>, locale: Locale, empty: &str) -> String {
    let Some(secs) = secs.filter(|value| value.is_finite() && *value >= 0.0) else {
        return empty.to_string();
    };
    let total = secs.floor() as u64;
    let days = total / 86_400;
    let hours = (total % 86_400) / 3_600;
    let minutes = (total % 3_600) / 60;
    let seconds = total % 60;
    if days > 0 {
        format!(
            "{} {}",
            tf("common.durationDays", locale, days),
            tf("common.durationHours", locale, hours)
        )
    } else if hours > 0 {
        format!(
            "{} {}",
            tf("common.durationHours", locale, hours),
            tf("common.durationMinutes", locale, minutes)
        )
    } else if minutes > 0 {
        format!(
            "{} {}",
            tf("common.durationMinutes", locale, minutes),
            tf("common.durationSeconds", locale, seconds)
        )
    } else {
        tf("common.durationSeconds", locale, seconds)
    }
}

/// Localized audit kind label with a passthrough for unknown kinds.
pub fn audit_kind_label(kind: &str, locale: Locale) -> String {
    match kind {
        "threshold" => t("monitoring.auditKindThreshold", locale).to_string(),
        "freeze" => t("monitoring.auditKindFreeze", locale).to_string(),
        "query-kill" => t("monitoring.auditKindQueryKill", locale).to_string(),
        "slow-query" => t("monitoring.auditKindSlowQuery", locale).to_string(),
        other => other.to_string(),
    }
}

fn group_decimal(value: f64, digits: usize) -> String {
    let formatted = format!("{value:.digits$}");
    let (sign, rest) = match formatted.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", formatted.as_str()),
    };
    let (integer, fraction) = match rest.split_once('.') {
        Some((integer, fraction)) => (integer, Some(fraction)),
        None => (rest, None),
    };
    let mut grouped = String::with_capacity(integer.len() + integer.len() / 3);
    for (index, ch) in integer.chars().enumerate() {
        if index > 0 && (integer.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    match fraction {
        Some(fraction) => format!("{sign}{grouped}.{fraction}"),
        None => format!("{sign}{grouped}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_use_grouped_thousands() {
        assert_eq!(count(Some(1_234_567.0), "-"), "1,234,567");
        assert_eq!(count(Some(12.5), "-"), "12.50");
        assert_eq!(count(None, "-"), "-");
    }

    #[test]
    fn numbers_respect_requested_precision() {
        assert_eq!(number(Some(1234.5), 2, "-"), "1,234.50");
        assert_eq!(number(Some(-1234.5), 1, "-"), "-1,234.5");
        assert_eq!(number(Some(f64::NAN), 1, "-"), "-");
    }

    #[test]
    fn bytes_match_web_tiers() {
        assert_eq!(bytes(Some(0.0), "-"), "0 B");
        assert_eq!(bytes(Some(1_024.0), "-"), "1.00 KB");
        assert_eq!(bytes(Some(1_572_864.0), "-"), "1.50 MB");
        assert_eq!(bytes(None, "-"), "-");
    }

    #[test]
    fn percent_has_no_leading_space() {
        assert_eq!(percent(Some(58.34), 1, "-"), "58.3%");
        assert_eq!(percent(None, 1, "-"), "-");
    }

    #[test]
    fn uptime_uses_locale_templates() {
        assert_eq!(uptime(Some(90.0), Locale::En, "-"), "1 min 30 sec");
        let zh = uptime(Some(90.0), Locale::Zh, "-");
        assert_eq!(
            zh,
            format!(
                "{} {}",
                tf("common.durationMinutes", Locale::Zh, 1),
                tf("common.durationSeconds", Locale::Zh, 30)
            )
        );
    }

    #[test]
    fn audit_kinds_are_localized() {
        assert_eq!(audit_kind_label("threshold", Locale::En), "Threshold");
        assert_eq!(audit_kind_label("unknown", Locale::En), "unknown");
    }
}
