use super::common::VectorTestContext;
use vector_client::types::{
    CollectionConfig, CompressionRatio, DistanceMetric, HnswConfig, IndexConfig, Memory,
    QuantizationConfig, QuantizationType,
};

/// Create collection with HNSW config and verify via collection_info
#[tokio::test]
async fn test_create_collection_with_hnsw_config() {
    let ctx = VectorTestContext::with_dimension(128);

    let hnsw = HnswConfig::new(16, 200)
        .with_full_scan_threshold(10000)
        .with_max_indexing_threads(2);

    let mut config = CollectionConfig::new(128, DistanceMetric::Cosine);
    config.index = IndexConfig::Hnsw(hnsw);

    ctx.manager
        .create_index("hnsw_test", config.clone())
        .await
        .expect("create");

    let meta = ctx
        .manager
        .get_index_metadata("hnsw_test")
        .expect("metadata");
    let stored = &meta.config;
    assert_eq!(stored.vector_size, 128);
    assert_eq!(stored.distance, DistanceMetric::Cosine);

    let IndexConfig::Hnsw(h) = &stored.index else {
        panic!("expected HNSW tier");
    };
    assert_eq!(h.m, 16);
    assert_eq!(h.ef_construct, 200);
    assert_eq!(h.full_scan_threshold, Some(10000));
    assert_eq!(h.max_indexing_threads, Some(2));
}

/// Create collection with Scalar quantization
#[tokio::test]
async fn test_create_collection_with_scalar_quantization() {
    let ctx = VectorTestContext::with_dimension(128);

    let qt = QuantizationType::Scalar {
        quantile: Some(0.99),
        memory: Some(Memory::Pinned),
    };
    let qc = QuantizationConfig { quant_type: qt };

    let mut config = CollectionConfig::new(128, DistanceMetric::Euclid);
    config.quantization_config = Some(qc);

    ctx.manager
        .create_index("scalar_quant_test", config.clone())
        .await
        .expect("create");

    let meta = ctx
        .manager
        .get_index_metadata("scalar_quant_test")
        .expect("metadata");
    let stored = &meta.config;
    let sq = stored.quantization_config.as_ref().expect("quant config");
    let qt = &sq.quant_type;
    match qt {
        QuantizationType::Scalar { quantile, memory } => {
            assert!((quantile.unwrap_or(0.0) - 0.99).abs() < 0.001);
            assert_eq!(*memory, Some(Memory::Pinned));
        }
        _ => panic!("expected Scalar quantization"),
    }
}

/// Create collection with Product quantization
#[tokio::test]
async fn test_create_collection_with_product_quantization() {
    let ctx = VectorTestContext::with_dimension(128);

    let qt = QuantizationType::Product {
        compression: CompressionRatio::X8,
        memory: Some(Memory::Cached),
    };
    let qc = QuantizationConfig { quant_type: qt };

    let mut config = CollectionConfig::new(128, DistanceMetric::Dot);
    config.quantization_config = Some(qc);

    ctx.manager
        .create_index("product_quant_test", config.clone())
        .await
        .expect("create");

    let meta = ctx
        .manager
        .get_index_metadata("product_quant_test")
        .expect("metadata");
    let stored = &meta.config;
    let sq = stored.quantization_config.as_ref().expect("quant config");
    let qt = &sq.quant_type;
    match qt {
        QuantizationType::Product {
            compression,
            memory,
        } => {
            assert_eq!(*compression, CompressionRatio::X8);
            assert_eq!(*memory, Some(Memory::Cached));
        }
        _ => panic!("expected Product quantization"),
    }
}

/// Create collection with Binary quantization
#[tokio::test]
async fn test_create_collection_with_binary_quantization() {
    let ctx = VectorTestContext::with_dimension(128);

    let qt = QuantizationType::Binary { memory: None };
    let qc = QuantizationConfig { quant_type: qt };

    let mut config = CollectionConfig::new(128, DistanceMetric::Cosine);
    config.quantization_config = Some(qc);

    ctx.manager
        .create_index("binary_quant_test", config.clone())
        .await
        .expect("create");

    let meta = ctx
        .manager
        .get_index_metadata("binary_quant_test")
        .expect("metadata");
    let stored = &meta.config;
    let sq = stored.quantization_config.as_ref().expect("quant config");
    let qt = &sq.quant_type;
    match qt {
        QuantizationType::Binary { memory } => {
            assert_eq!(*memory, None);
        }
        _ => panic!("expected Binary quantization"),
    }
}

/// Create collection with all advanced options
#[tokio::test]
async fn test_create_collection_full_config() {
    let ctx = VectorTestContext::with_dimension(256);

    let hnsw = HnswConfig::new(32, 128).with_full_scan_threshold(5000);
    let qt = QuantizationType::Scalar {
        quantile: None,
        memory: Some(Memory::Pinned),
    };
    let qc = QuantizationConfig { quant_type: qt };

    let mut config = CollectionConfig::new(256, DistanceMetric::Euclid);
    config.index = IndexConfig::Hnsw(hnsw);
    config.quantization_config = Some(qc);
    config.max_points = Some(1_000_000);

    ctx.manager
        .create_index("full_config_test", config.clone())
        .await
        .expect("create");

    let meta = ctx
        .manager
        .get_index_metadata("full_config_test")
        .expect("metadata");
    let stored = &meta.config;
    assert_eq!(stored.vector_size, 256);
    assert_eq!(stored.distance, DistanceMetric::Euclid);
    assert!(matches!(stored.index, IndexConfig::Hnsw(_)));
    assert!(stored.quantization_config.is_some());
}

/// Manhattan distance collection
#[tokio::test]
async fn test_create_collection_manhattan() {
    let ctx = VectorTestContext::with_dimension(64);

    let config = CollectionConfig::new(64, DistanceMetric::Manhattan);

    ctx.manager
        .create_index("manhattan_test", config)
        .await
        .expect("create");
    assert!(ctx.manager.index_exists("manhattan_test"));
}
