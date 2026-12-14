//! Shared semantic helpers for vector index DDL.
//!
//! `CREATE VECTOR INDEX` can arrive through two transports: the GQL
//! statement pipeline (parser → binder → planner → the vector operator)
//! and the HTTP / gRPC index endpoints, which carry structured options.
//! All three must build the engine configuration identically, so the
//! mapping lives here once and every entry point calls into it.

#[cfg(feature = "vector")]
use crate::parser::ast::vector::VectorDistance;
use crate::parser::ast::vector::{CompressionRatioKind, QuantizationKind, VectorIndexKind};

/// Map a GQL distance token to the engine metric.
#[cfg(feature = "vector")]
pub fn distance_metric(distance: VectorDistance) -> simvec::DistanceMetric {
    match distance {
        VectorDistance::Cosine => simvec::DistanceMetric::Cosine,
        VectorDistance::Euclidean => simvec::DistanceMetric::Euclid,
        VectorDistance::Dot => simvec::DistanceMetric::Dot,
        VectorDistance::Manhattan => simvec::DistanceMetric::Manhattan,
    }
}

/// Parse a quantization kind from its wire/DSL spelling.
///
/// Accepts the same tokens as the GQL parser: `scalar`, `binary`,
/// `product`/`pq`, and `none`/`disabled`/`off` (which disable
/// quantization and therefore map to `None`).
pub fn quantization_kind_from_str(raw: &str) -> Option<Option<QuantizationKind>> {
    match raw.to_lowercase().as_str() {
        "none" | "disabled" | "off" => Some(None),
        "scalar" => Some(Some(QuantizationKind::Scalar)),
        "binary" => Some(Some(QuantizationKind::Binary)),
        "product" | "pq" => Some(Some(QuantizationKind::Product)),
        _ => None,
    }
}

/// Parse a product-quantization compression ratio (`x4`…`x64` or `4`…`64`).
pub fn compression_from_str(raw: &str) -> Option<CompressionRatioKind> {
    match raw.to_lowercase().as_str() {
        "x4" | "4" => Some(CompressionRatioKind::X4),
        "x8" | "8" => Some(CompressionRatioKind::X8),
        "x16" | "16" => Some(CompressionRatioKind::X16),
        "x32" | "32" => Some(CompressionRatioKind::X32),
        "x64" | "64" => Some(CompressionRatioKind::X64),
        _ => None,
    }
}

/// Structured options for building a collection configuration.
///
/// Storage-layout knobs (`shard_number`, `on_disk_payload`, …) are carried
/// only by the HTTP/gRPC entry points; the GQL statement pipeline leaves them
/// at `None` so the statement grammar does not grow transport-specific
/// keywords. Every field is optional: `None` means "engine or backend
/// default".
#[derive(Debug, Clone, Default)]
pub struct CollectionOptions {
    pub kind: Option<VectorIndexKind>,
    pub hnsw_m: Option<usize>,
    pub hnsw_ef_construct: Option<usize>,
    pub hnsw_full_scan_threshold: Option<usize>,
    pub hnsw_max_indexing_threads: Option<usize>,
    pub hnsw_on_disk: Option<bool>,
    pub hnsw_payload_m: Option<usize>,
    pub quantization: Option<QuantizationKind>,
    pub quantile: Option<f32>,
    pub compression: Option<CompressionRatioKind>,
    pub always_ram: Option<bool>,
    pub shard_number: Option<usize>,
    pub replication_factor: Option<usize>,
    pub write_consistency_factor: Option<usize>,
    pub on_disk_payload: Option<bool>,
    pub vectors_on_disk: Option<bool>,
    pub max_points: Option<u64>,
}

/// Build the engine collection config from DDL parameters.
///
/// This is the single source of truth for how `CREATE VECTOR INDEX`
/// options turn into a [`simvec::CollectionConfig`]; the query operator
/// and the HTTP / gRPC index endpoints all route through it so the
/// transports cannot drift from the statement pipeline.
#[cfg(feature = "vector")]
pub fn build_collection_config(
    vector_size: usize,
    distance: simvec::DistanceMetric,
    options: &CollectionOptions,
) -> Result<simvec::CollectionConfig, String> {
    let kind = options.kind.unwrap_or_default();
    let mut config = match kind {
        VectorIndexKind::Dense => simvec::CollectionConfig::new(vector_size, distance),
        VectorIndexKind::Sparse => {
            if !matches!(
                distance,
                simvec::DistanceMetric::Cosine | simvec::DistanceMetric::Dot
            ) {
                return Err(format!(
                    "sparse vector indexes support only cosine or dot distance, got {distance:?}"
                ));
            }
            simvec::CollectionConfig::with_sparse(distance)
        }
    };

    if kind == VectorIndexKind::Sparse
        && (options.hnsw_m.is_some()
            || options.hnsw_ef_construct.is_some()
            || options.hnsw_full_scan_threshold.is_some()
            || options.hnsw_max_indexing_threads.is_some()
            || options.hnsw_on_disk.is_some()
            || options.hnsw_payload_m.is_some()
            || options.quantization.is_some()
            || options.vectors_on_disk.is_some())
    {
        return Err("sparse vector indexes do not support ANN or quantization options".to_string());
    }

    let has_hnsw = options.hnsw_m.is_some()
        || options.hnsw_ef_construct.is_some()
        || options.hnsw_full_scan_threshold.is_some()
        || options.hnsw_max_indexing_threads.is_some()
        || options.hnsw_on_disk.is_some()
        || options.hnsw_payload_m.is_some();
    if has_hnsw {
        let mut hnsw = simvec::HnswConfig::default();
        if let Some(m) = options.hnsw_m {
            hnsw.m = m;
        }
        if let Some(ef_construct) = options.hnsw_ef_construct {
            hnsw.ef_construct = ef_construct;
        }
        if let Some(threshold) = options.hnsw_full_scan_threshold {
            hnsw.full_scan_threshold = Some(threshold);
        }
        if let Some(threads) = options.hnsw_max_indexing_threads {
            hnsw.max_indexing_threads = Some(threads);
        }
        // `on_disk` and `payload_m` are Qdrant-era knobs. The engine now
        // takes placement from the storage layer and builds one graph per
        // collection, so there is nothing to set; the DDL keywords survive so
        // existing statements keep parsing, and the warning below says so out
        // loud instead of letting the value disappear.
        if options.hnsw_on_disk.is_some() || options.hnsw_payload_m.is_some() {
            log::warn!(
                "hnsw on_disk/payload_m are not supported by the local vector engine and are ignored"
            );
        }
        hnsw.validate()
            .map_err(|e| format!("invalid HNSW parameters: {}", e))?;
        config = config.with_hnsw(hnsw);
    }

    if let Some(kind) = options.quantization {
        if options.compression.is_some() && !matches!(kind, QuantizationKind::Product) {
            return Err(format!(
                "compression requires quantization=PRODUCT, got quantization={:?}; omit compression or use PRODUCT",
                kind
            ));
        }
        let cfg = match kind {
            QuantizationKind::Scalar => {
                let mut cfg = simvec::QuantizationConfig::scalar(options.quantile.unwrap_or(0.99));
                if let Some(memory) = quantization_memory(options.always_ram) {
                    cfg = cfg.with_memory(memory);
                }
                cfg
            }
            QuantizationKind::Binary => {
                let mut cfg = simvec::QuantizationConfig::binary();
                if let Some(memory) = quantization_memory(options.always_ram) {
                    cfg = cfg.with_memory(memory);
                }
                cfg
            }
            QuantizationKind::Product => {
                let ratio = match options.compression {
                    Some(CompressionRatioKind::X4) => simvec::CompressionRatio::X4,
                    Some(CompressionRatioKind::X8) => simvec::CompressionRatio::X8,
                    Some(CompressionRatioKind::X16) => simvec::CompressionRatio::X16,
                    Some(CompressionRatioKind::X32) => simvec::CompressionRatio::X32,
                    Some(CompressionRatioKind::X64) => simvec::CompressionRatio::X64,
                    None => simvec::CompressionRatio::X4,
                };
                let mut cfg = simvec::QuantizationConfig::product(ratio);
                if let Some(memory) = quantization_memory(options.always_ram) {
                    cfg = cfg.with_memory(memory);
                }
                cfg
            }
        };
        cfg.validate(vector_size)
            .map_err(|e| format!("invalid quantization parameters: {}", e))?;
        config = config.with_quantization(cfg);
    }

    // Storage layout: rejected here rather than at the engine so every
    // transport reports the same message.
    if options.shard_number == Some(0) {
        return Err("shard_number must be >= 1 when set".to_string());
    }
    if options.replication_factor == Some(0) {
        return Err("replication_factor must be >= 1 when set".to_string());
    }
    if options.write_consistency_factor == Some(0) {
        return Err("write_consistency_factor must be >= 1 when set".to_string());
    }
    if let (Some(write), Some(replication)) =
        (options.write_consistency_factor, options.replication_factor)
    {
        if write > replication {
            return Err(format!(
                "write_consistency_factor {write} must not exceed replication_factor {replication}"
            ));
        }
    }
    if options.max_points == Some(0) {
        return Err("max_points must be >= 1 when set".to_string());
    }

    // The validations above stay so a bad statement fails identically on every
    // transport, but the values themselves have no field to land in: these are
    // cluster/shape knobs from the remote engine, and a single-node engine
    // derives placement from `[vector.local.storage]`.
    if options.shard_number.is_some()
        || options.replication_factor.is_some()
        || options.write_consistency_factor.is_some()
        || options.on_disk_payload.is_some()
        || options.vectors_on_disk.is_some()
    {
        log::warn!(
            "shard_number/replication_factor/write_consistency_factor/on_disk_payload/\
             vectors_on_disk are remote-only and are ignored by the local vector engine"
        );
    }
    config.max_points = options.max_points;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_matches_vector_size_and_distance() {
        #[cfg(feature = "vector")]
        {
            let config = build_collection_config(
                128,
                simvec::DistanceMetric::Cosine,
                &CollectionOptions::default(),
            )
            .expect("config");
            assert_eq!(config.vector_size, 128);
            assert_eq!(config.max_points, None);
        }
    }

    #[test]
    fn compression_without_product_quantization_is_rejected() {
        #[cfg(feature = "vector")]
        {
            let err = build_collection_config(
                128,
                simvec::DistanceMetric::Cosine,
                &CollectionOptions {
                    quantization: Some(QuantizationKind::Scalar),
                    compression: Some(CompressionRatioKind::X8),
                    ..CollectionOptions::default()
                },
            )
            .unwrap_err();
            assert!(err.contains("PRODUCT"));
        }
    }

    #[test]
    fn ann_options_land_on_the_config() {
        #[cfg(feature = "vector")]
        {
            let config = build_collection_config(
                64,
                simvec::DistanceMetric::Euclid,
                &CollectionOptions {
                    hnsw_m: Some(24),
                    hnsw_ef_construct: Some(128),
                    hnsw_on_disk: Some(true),
                    shard_number: Some(4),
                    replication_factor: Some(2),
                    write_consistency_factor: Some(1),
                    on_disk_payload: Some(true),
                    vectors_on_disk: Some(true),
                    max_points: Some(1_000_000),
                    ..CollectionOptions::default()
                },
            )
            .expect("config");
            // The remote-layout keywords are accepted and validated, then
            // dropped: the engine config has no field for them, so the only
            // thing to assert is that they do not disturb the rest.
            assert_eq!(config.max_points, Some(1_000_000));
            match config.index {
                simvec::IndexConfig::Hnsw(hnsw) => {
                    assert_eq!(hnsw.m, 24);
                    assert_eq!(hnsw.ef_construct, 128);
                }
                other => panic!("expected HNSW, got {other:?}"),
            }
        }
    }

    #[test]
    fn write_consistency_above_replication_is_rejected() {
        #[cfg(feature = "vector")]
        {
            let err = build_collection_config(
                64,
                simvec::DistanceMetric::Cosine,
                &CollectionOptions {
                    replication_factor: Some(1),
                    write_consistency_factor: Some(2),
                    ..CollectionOptions::default()
                },
            )
            .unwrap_err();
            assert!(err.contains("must not exceed"));
        }
    }

    #[test]
    fn wire_tokens_parse() {
        assert_eq!(
            quantization_kind_from_str("scalar"),
            Some(Some(QuantizationKind::Scalar))
        );
        assert_eq!(quantization_kind_from_str("off"), Some(None));
        assert_eq!(quantization_kind_from_str("bogus"), None);
        assert_eq!(compression_from_str("X16"), Some(CompressionRatioKind::X16));
        assert_eq!(compression_from_str("32"), Some(CompressionRatioKind::X32));
        assert_eq!(compression_from_str("x3"), None);
    }
}

/// Map the boolean `always_ram` flag onto the engine's three-state placement.
///
/// `true` pins the quantized codes in memory, `false` follows the collection
/// placement. `Cold` has no boolean spelling and stays reachable only through
/// the engine API.
#[cfg(feature = "vector")]
fn quantization_memory(always_ram: Option<bool>) -> Option<simvec::Memory> {
    always_ram.map(|always_ram| {
        if always_ram {
            simvec::Memory::Pinned
        } else {
            simvec::Memory::Cached
        }
    })
}
