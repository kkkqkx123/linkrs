//! Observability helpers owned by the transport layer.
//!
//! The engine records exactly one portrait per materialized execution (see the
//! query pipeline). Streaming results are consumed by their transport, so the
//! transport reports that single record through [`query_record`] instead of
//! every transport growing its own copy of the assembly logic.
//!
//! [`http_metrics`] adds the transport view (RED) and [`resource_sampler`]
//! samples the host on its own thread, so nothing here runs inside a query.

pub mod http_metrics;
pub mod process_metrics;
pub mod query_record;
pub mod resource_sampler;
