//! Statistics Information Module
//!
//! Provide the functionality for managing and collecting statistical information required by the query optimizer.
//!
//! ## Module Structure
//!
//! “Manager” refers to a statistical information manager that oversees and manages all statistical data in a centralized manner.
//! `tag` – Statistics on tag usage
//! “Edge” – Statistical information about the type of edges
//! “Property” – Statistical information about properties.
//! `histogram` – Statistical information in the form of a histogram.
//! “Feedback” – A module for collecting runtime statistics and feedback.

pub mod collector;
pub mod counts_gate;
pub mod degree_sketch;
pub mod edge;
pub mod feedback;
pub mod histogram;
pub mod manager;
pub mod property;
pub mod tag;
pub mod view;

// Re-export the main types from the feedback module.
pub use collector::{CollectedSummary, StatisticsCollector};
pub use counts_gate::{plan_is_counts_only, plan_skips_statistics};
pub use degree_sketch::{split_weighted_ranges, DegreeSketchSample};
pub use edge::{EdgeEndpointCensus, EdgeTypeStatistics, HotVertexInfo, SkewnessLevel};
pub use feedback::{
    generate_query_fingerprint, normalize_query, CardinalityFeedbackManager, DecisionFeedbackStore,
    DecorrelationAdvice, FeedbackDrivenSelectivity, OperatorFeedback, QueryExecutionFeedback,
    QueryFeedbackHistory, SelectivityFeedbackManager,
};
pub use histogram::{RangeCondition, ValueHistogram, ValueHistogramBucket};
pub use manager::StatisticsManager;
pub use property::{PropertyCombinationStats, PropertyStatistics};
pub use tag::TagStatistics;
pub use view::StatsView;
