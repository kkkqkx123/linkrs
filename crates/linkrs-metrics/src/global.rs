//! Process-wide statistics handle.
//!
//! Layers below the server crate (storage, transaction, query) have no
//! `StatsManager` in hand and should not grow one more constructor parameter
//! along every call path just to report an `fsync`. The server installs the
//! manager once at startup; those layers call [`add`]/[`stats`] and get a
//! cheap `None` when the process has no statistics (tests, tools, embedded
//! shells).
//!
//! Installing twice is a no-op: the first manager wins, because a second one
//! would silently split every counter in two.

use std::sync::{Arc, OnceLock};

use crate::manager::{MetricType, StatsManager};

static GLOBAL: OnceLock<Arc<StatsManager>> = OnceLock::new();

/// Install the process-wide manager. Returns `false` when one was already
/// installed.
pub fn install(stats: Arc<StatsManager>) -> bool {
    GLOBAL.set(stats).is_ok()
}

/// The process-wide manager, when a server installed one.
pub fn stats() -> Option<&'static Arc<StatsManager>> {
    GLOBAL.get()
}

/// Increment one metric on the process-wide manager, if there is one.
#[inline]
pub fn add(metric_type: MetricType) {
    if let Some(stats) = GLOBAL.get() {
        stats.add_value(metric_type);
    }
}

/// Increment one metric by `amount` on the process-wide manager.
#[inline]
pub fn add_with_amount(metric_type: MetricType, amount: u64) {
    if let Some(stats) = GLOBAL.get() {
        stats.add_value_with_amount(metric_type, amount);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_is_first_wins() {
        let first = Arc::new(StatsManager::new());
        // A second install in the same process must not replace the first.
        let _ = install(first.clone());
        let second = Arc::new(StatsManager::new());
        assert!(!install(second));
        assert!(stats().is_some());
    }
}
