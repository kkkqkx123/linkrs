//! Recall-stage tunables shared by hybrid search entry points.
//!
//! Only server-side policy lives here: which `(tag, field)` indexes are
//! volatile and how their hits decay at read time. Per-request graph
//! diffusion parameters stay request-level (query crate); this section
//! never carries them.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Volatility classification for one `(tag, field)` index, keyed
/// `"tag.field"` in configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Volatility {
    /// Content goes stale; hits decay by age.
    Volatile,
    /// Content does not go stale; hits are never decayed. This is the
    /// classification of every unlisted `(tag, field)`.
    #[default]
    Timeless,
}

fn default_half_life_days() -> f64 {
    90.0
}

fn default_decay_floor() -> f64 {
    0.75
}

fn default_stale_days() -> u64 {
    60
}

fn default_date_property() -> String {
    "verified_at".to_string()
}

/// Read-time freshness policy for volatile indexed fields.
///
/// ```toml
/// [recall.freshness]
/// enabled = true
/// half_life_days = 90
/// decay_floor = 0.75
/// stale_days = 60
/// date_property = "verified_at"
///
/// [recall.freshness.classification]
/// "note.model_limits" = "volatile"
/// "person.values" = "timeless"
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FreshnessConfig {
    /// Master switch. When false, no hit is ever decayed, regardless
    /// of classification.
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_half_life_days")]
    pub half_life_days: f64,
    /// Score multiplier floor approached as content ages.
    #[serde(default = "default_decay_floor")]
    pub decay_floor: f64,
    /// Age in days beyond which hits gain a stale hint.
    #[serde(default = "default_stale_days")]
    pub stale_days: u64,
    /// Vertex property holding the verification date.
    #[serde(default = "default_date_property")]
    pub date_property: String,
    /// Per-`(tag, field)` volatility, keyed `"tag.field"`.
    #[serde(default)]
    pub classification: HashMap<String, Volatility>,
}

impl Default for FreshnessConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            half_life_days: default_half_life_days(),
            decay_floor: default_decay_floor(),
            stale_days: default_stale_days(),
            date_property: default_date_property(),
            classification: HashMap::new(),
        }
    }
}

impl FreshnessConfig {
    /// Whether `(tag, field)` content is volatile under this policy.
    /// Unlisted pairs are timeless.
    pub fn is_volatile(&self, tag: &str, field: &str) -> bool {
        self.enabled
            && self.classification.get(&format!("{tag}.{field}")) == Some(&Volatility::Volatile)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.half_life_days.is_finite() || self.half_life_days <= 0.0 {
            return Err(format!(
                "recall freshness half_life_days must be a positive finite number, got {}",
                self.half_life_days
            ));
        }
        if !self.decay_floor.is_finite() || !(0.0..=1.0).contains(&self.decay_floor) {
            return Err(format!(
                "recall freshness decay_floor must be in [0, 1], got {}",
                self.decay_floor
            ));
        }
        if self.date_property.is_empty() {
            return Err("recall freshness date_property must be non-empty".to_string());
        }
        for key in self.classification.keys() {
            if key.trim().is_empty() {
                return Err("recall freshness classification keys must be non-empty".to_string());
            }
            let mut parts = key.split('.');
            let valid = matches!(
                (parts.next(), parts.next(), parts.next()),
                (Some(tag), Some(field), None) if !tag.is_empty() && !field.is_empty()
            );
            if !valid || key.trim() != key {
                return Err(format!(
                    "recall freshness classification key must be 'tag.field' without surrounding whitespace, got {key:?}"
                ));
            }
        }
        Ok(())
    }
}

/// Top-level recall tunables.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecallConfig {
    #[serde(default)]
    pub freshness: FreshnessConfig,
}

impl RecallConfig {
    pub fn validate(&self) -> Result<(), String> {
        self.freshness.validate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freshness_policy_classifies_and_validates() {
        let mut config = FreshnessConfig {
            enabled: true,
            classification: HashMap::from([
                ("note.model_limits".to_string(), Volatility::Volatile),
                ("person.values".to_string(), Volatility::Timeless),
            ]),
            ..Default::default()
        };
        assert!(config.is_volatile("note", "model_limits"));
        assert!(!config.is_volatile("person", "values"));
        assert!(!config.is_volatile("other", "field"));
        assert!(config.validate().is_ok());

        config.enabled = false;
        assert!(!config.is_volatile("note", "model_limits"));

        let bad_floor = FreshnessConfig {
            decay_floor: 1.5,
            ..Default::default()
        };
        assert!(bad_floor.validate().is_err());
        let bad_key = FreshnessConfig {
            classification: HashMap::from([("".to_string(), Volatility::Volatile)]),
            ..Default::default()
        };
        assert!(bad_key.validate().is_err());
    }

    #[test]
    fn freshness_classification_key_requires_tag_field_shape() {
        for bad in [
            "person",
            ".values",
            "person.",
            "person.values.extra",
            " person.values",
            "person.values ",
        ] {
            let config = FreshnessConfig {
                classification: HashMap::from([(bad.to_string(), Volatility::Volatile)]),
                ..Default::default()
            };
            assert!(config.validate().is_err(), "key {bad:?} must be rejected");
        }
        let good = FreshnessConfig {
            classification: HashMap::from([(
                "note.model_limits".to_string(),
                Volatility::Volatile,
            )]),
            ..Default::default()
        };
        assert!(good.validate().is_ok());
    }

    #[test]
    fn recall_section_deserializes_from_toml() {
        // `RecallConfig` is the value of the top-level `[recall]`
        // section, so its own TOML shape starts at `[freshness]`.
        let toml = r#"
[freshness]
enabled = true
half_life_days = 30
decay_floor = 0.5
stale_days = 10
date_property = "checked_at"

[freshness.classification]
"note.model_limits" = "volatile"
"#;
        let config: RecallConfig = toml::from_str(toml).expect("recall section parses");
        assert!(config.freshness.is_volatile("note", "model_limits"));
        assert_eq!(config.freshness.half_life_days, 30.0);
        config.validate().expect("recall section validates");
    }

    #[test]
    fn recall_section_merges_into_global_config() {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new().expect("temp config");
        write!(
            file,
            r#"
[recall.freshness]
enabled = true
half_life_days = 45
decay_floor = 0.6
stale_days = 30
date_property = "checked_at"

[recall.freshness.classification]
"note.model_limits" = "volatile"
"person.values" = "timeless"
"#
        )
        .expect("write temp config");
        let config = crate::Config::load(file.path()).expect("config loads");
        let freshness = &config.common.recall.freshness;
        assert!(freshness.enabled);
        assert_eq!(freshness.half_life_days, 45.0);
        assert_eq!(freshness.decay_floor, 0.6);
        assert_eq!(freshness.stale_days, 30);
        assert_eq!(freshness.date_property, "checked_at");
        assert!(freshness.is_volatile("note", "model_limits"));
        assert!(!freshness.is_volatile("person", "values"));
    }
}
