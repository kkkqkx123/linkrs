use tonic::Status;

use crate::error::VectorClientError;
use crate::types::*;

use super::super::common::convert::extract_search_params;
use super::super::common::distance_utils::{inbound_result_score, outbound_score_threshold};

impl From<Status> for VectorClientError {
    fn from(status: Status) -> Self {
        match status.code() {
            tonic::Code::NotFound => {
                let msg = status.message().to_string();
                if msg.contains("collection") || msg.contains("Collection") {
                    VectorClientError::CollectionNotFound(msg)
                } else {
                    VectorClientError::PointNotFound(msg, String::new())
                }
            }
            tonic::Code::AlreadyExists => {
                VectorClientError::CollectionAlreadyExists(status.message().to_string())
            }
            tonic::Code::InvalidArgument => {
                VectorClientError::InternalError(status.message().to_string())
            }
            tonic::Code::Unavailable | tonic::Code::DeadlineExceeded => {
                VectorClientError::ConnectionFailed(status.message().to_string())
            }
            _ => VectorClientError::QdrantGrpcError {
                code: status.code() as u32,
                message: status.to_string(),
            },
        }
    }
}

use super::proto;

const SPARSE_VECTOR_NAME: &str = "sparse";

pub fn point_id_to_proto(id: &str) -> proto::PointId {
    if let Ok(num) = id.parse::<u64>() {
        proto::PointId {
            point_id_options: Some(proto::point_id::PointIdOptions::Num(num)),
        }
    } else {
        proto::PointId {
            point_id_options: Some(proto::point_id::PointIdOptions::Uuid(id.to_string())),
        }
    }
}

pub fn point_struct_to_proto(point: &VectorPoint) -> proto::PointStruct {
    let id = point_id_to_proto(&point.id.to_string());

    let vectors = match point.data() {
        Some(VectorData::Sparse { indices, values }) => proto::Vectors {
            vectors_options: Some(proto::vectors::VectorsOptions::Vectors(
                proto::NamedVectors {
                    vectors: std::collections::HashMap::from([(
                        SPARSE_VECTOR_NAME.to_string(),
                        proto::Vector {
                            data: values.clone(),
                            indices: Some(proto::SparseIndices {
                                data: indices.clone(),
                            }),
                            vectors_count: None,
                        },
                    )]),
                },
            )),
        },
        _ => proto::Vectors {
            vectors_options: Some(proto::vectors::VectorsOptions::Vector(proto::Vector {
                data: point.vector().to_vec(),
                indices: None,
                vectors_count: None,
            })),
        },
    };

    let payload = point
        .payload
        .as_ref()
        .map(payload_to_proto_map)
        .unwrap_or_default();

    proto::PointStruct {
        id: Some(id),
        payload,
        vectors: Some(vectors),
    }
}

pub fn payload_to_proto_map(payload: &Payload) -> std::collections::HashMap<String, proto::Value> {
    payload
        .iter()
        .map(|(k, v)| (k.clone(), json_value_to_proto_value(v)))
        .collect()
}

fn json_value_to_proto_value(v: &serde_json::Value) -> proto::Value {
    match v {
        serde_json::Value::Null => proto::Value {
            kind: Some(proto::value::Kind::NullValue(0)),
        },
        serde_json::Value::Bool(b) => proto::Value {
            kind: Some(proto::value::Kind::BoolValue(*b)),
        },
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                proto::Value {
                    kind: Some(proto::value::Kind::IntegerValue(i)),
                }
            } else if let Some(f) = n.as_f64() {
                proto::Value {
                    kind: Some(proto::value::Kind::DoubleValue(f)),
                }
            } else {
                proto::Value {
                    kind: Some(proto::value::Kind::NullValue(0)),
                }
            }
        }
        serde_json::Value::String(s) => proto::Value {
            kind: Some(proto::value::Kind::StringValue(s.clone())),
        },
        serde_json::Value::Array(arr) => {
            let values: Vec<proto::Value> = arr.iter().map(json_value_to_proto_value).collect();
            proto::Value {
                kind: Some(proto::value::Kind::ListValue(proto::ListValue { values })),
            }
        }
        serde_json::Value::Object(obj) => {
            let fields: std::collections::HashMap<String, proto::Value> = obj
                .iter()
                .map(|(k, v)| (k.clone(), json_value_to_proto_value(v)))
                .collect();
            proto::Value {
                kind: Some(proto::value::Kind::StructValue(proto::Struct { fields })),
            }
        }
    }
}

fn proto_value_to_json_value(v: &proto::Value) -> serde_json::Value {
    match &v.kind {
        Some(proto::value::Kind::NullValue(_)) => serde_json::Value::Null,
        Some(proto::value::Kind::DoubleValue(f)) => {
            if f.is_finite() {
                serde_json::Value::Number(
                    serde_json::Number::from_f64(*f).expect("finite f64 should convert"),
                )
            } else {
                serde_json::Value::Null
            }
        }
        Some(proto::value::Kind::IntegerValue(i)) => {
            serde_json::Value::Number(serde_json::Number::from(*i))
        }
        Some(proto::value::Kind::StringValue(s)) => serde_json::Value::String(s.clone()),
        Some(proto::value::Kind::BoolValue(b)) => serde_json::Value::Bool(*b),
        Some(proto::value::Kind::StructValue(s)) => {
            let mut map = serde_json::Map::new();
            for (k, v) in &s.fields {
                map.insert(k.clone(), proto_value_to_json_value(v));
            }
            serde_json::Value::Object(map)
        }
        Some(proto::value::Kind::ListValue(l)) => {
            let arr: Vec<serde_json::Value> =
                l.values.iter().map(proto_value_to_json_value).collect();
            serde_json::Value::Array(arr)
        }
        None => serde_json::Value::Null,
    }
}

/// Translate a shared metric into its proto enum value.
///
/// Only metrics Qdrant actually supports are accepted; anything else must be
/// rejected at the API entry points before reaching a transport.
pub fn distance_to_proto(distance: DistanceMetric) -> Result<proto::Distance, VectorClientError> {
    match distance {
        DistanceMetric::Cosine => Ok(proto::Distance::Cosine),
        DistanceMetric::Euclid => Ok(proto::Distance::Euclid),
        DistanceMetric::Dot => Ok(proto::Distance::Dot),
        DistanceMetric::Manhattan => Ok(proto::Distance::Manhattan),
    }
}

pub fn collection_config_to_create(
    name: &str,
    cfg: &CollectionConfig,
) -> Result<proto::CreateCollection, VectorClientError> {
    let distance = distance_to_proto(cfg.distance)?;

    let hnsw_config: Option<proto::HnswConfigDiff> = match &cfg.index {
        IndexConfig::Hnsw(hnsw) => Some(proto::HnswConfigDiff {
            m: Some(hnsw.m as u64),
            ef_construct: Some(hnsw.ef_construct as u64),
            full_scan_threshold: hnsw.full_scan_threshold.map(|v| v as u64),
            max_indexing_threads: hnsw.max_indexing_threads.map(|v| v as u64),
            on_disk: hnsw.on_disk,
            payload_m: hnsw.payload_m.map(|v| v as u64),
        }),
        _ => None,
    };

    let quantization_config: Option<proto::QuantizationConfig> = cfg
        .quantization_config
        .as_ref()
        .map(|qc| match &qc.quant_type {
            QuantizationType::Scalar {
                quantile,
                always_ram,
            } => proto::QuantizationConfig {
                quantization: Some(proto::quantization_config::Quantization::Scalar(
                    proto::ScalarQuantization {
                        r#type: proto::QuantizationType::Int8 as i32,
                        quantile: *quantile,
                        always_ram: *always_ram,
                    },
                )),
            },
            QuantizationType::Product {
                compression,
                always_ram,
            } => {
                let ratio = match compression {
                    CompressionRatio::X4 => proto::CompressionRatio::X4,
                    CompressionRatio::X8 => proto::CompressionRatio::X8,
                    CompressionRatio::X16 => proto::CompressionRatio::X16,
                    CompressionRatio::X32 => proto::CompressionRatio::X32,
                    CompressionRatio::X64 => proto::CompressionRatio::X64,
                };
                proto::QuantizationConfig {
                    quantization: Some(proto::quantization_config::Quantization::Product(
                        proto::ProductQuantization {
                            compression: ratio as i32,
                            always_ram: *always_ram,
                        },
                    )),
                }
            }
            QuantizationType::Binary { always_ram } => proto::QuantizationConfig {
                quantization: Some(proto::quantization_config::Quantization::Binary(
                    proto::BinaryQuantization {
                        always_ram: *always_ram,
                    },
                )),
            },
        });

    let sparse = cfg.kind == simvec::VectorKind::Sparse;
    let vectors_config = if sparse {
        proto::VectorsConfig {
            config: Some(proto::vectors_config::Config::ParamsMap(
                proto::VectorParamsMap {
                    map: std::collections::HashMap::new(),
                },
            )),
        }
    } else {
        proto::VectorsConfig {
            config: Some(proto::vectors_config::Config::Params(proto::VectorParams {
                size: cfg.vector_size as u64,
                distance: distance as i32,
                // Nested per-vector params mirror the collection-level values.
                hnsw_config: hnsw_config.clone(),
                quantization_config: quantization_config.clone(),
                on_disk: cfg.vectors_on_disk,
                datatype: None,
                multivector_config: None,
            })),
        }
    };
    let sparse_vectors_config = sparse.then(|| proto::SparseVectorConfig {
        map: std::collections::HashMap::from([(
            SPARSE_VECTOR_NAME.to_string(),
            proto::SparseVectorParams {
                index: None,
                modifier: None,
            },
        )]),
    });

    // Storage-engine hints travel as their own diff messages; an absent
    // sub-block leaves the server default untouched.
    let (wal_config, optimizers_config, strict_mode_config) = match cfg.storage_hints.as_ref() {
        None => (None, None, None),
        Some(hints) => (
            hints.wal.as_ref().map(|wal| proto::WalConfigDiff {
                wal_capacity_mb: wal.wal_capacity_mb,
                wal_segments_ahead: wal.wal_segments_ahead,
            }),
            hints
                .optimizers
                .as_ref()
                .map(|optimizers| proto::OptimizersConfigDiff {
                    deleted_threshold: optimizers.deleted_threshold,
                    vacuum_min_vector_number: optimizers.vacuum_min_vector_number,
                    default_segment_number: optimizers.default_segment_number,
                    max_segment_size: optimizers.max_segment_size,
                    memmap_threshold: optimizers.memmap_threshold,
                    indexing_threshold: optimizers.indexing_threshold,
                    flush_interval_sec: optimizers.flush_interval_sec,
                    max_optimization_threads: optimizers.max_optimization_threads,
                }),
            hints
                .strict_mode_enabled
                .map(|enabled| proto::StrictModeConfig {
                    enabled: Some(enabled),
                    max_query_limit: None,
                    max_timeout: None,
                    unindexed_filtering_retrieve: None,
                    unindexed_filtering_update: None,
                    search_max_hnsw_ef: None,
                    search_allow_exact: None,
                    search_max_oversampling: None,
                }),
        ),
    };

    Ok(proto::CreateCollection {
        collection_name: name.to_string(),
        hnsw_config,
        wal_config,
        optimizers_config,
        shard_number: cfg.shard_number.map(|v| v as u32),
        on_disk_payload: cfg.on_disk_payload,
        timeout: None,
        vectors_config: Some(vectors_config),
        replication_factor: cfg.replication_factor.map(|v| v as u32),
        write_consistency_factor: cfg.write_consistency_factor.map(|v| v as u32),
        init_from_collection: None,
        quantization_config,
        sharding_method: None,
        sparse_vectors_config,
        strict_mode_config,
    })
}

pub fn upsert_result_from_proto(result: proto::UpdateResult) -> UpsertResult {
    UpsertResult {
        operation_id: result.operation_id,
        status: if result.status() == proto::UpdateStatus::Completed {
            UpsertStatus::Completed
        } else {
            UpsertStatus::Acknowledged
        },
    }
}

/// Whether an update result acknowledges completion of the whole batch.
///
/// Used to report delete counts honestly: only `Completed` means every
/// requested id was processed.
pub fn update_result_completed(result: &proto::UpdateResult) -> bool {
    result.status() == proto::UpdateStatus::Completed
}

fn extract_point_core(
    id: &Option<proto::PointId>,
    payload: &std::collections::HashMap<String, proto::Value>,
    vectors: &Option<proto::Vectors>,
) -> (
    String,
    Option<Payload>,
    Option<Vec<f32>>,
    Option<VectorData>,
) {
    let id = id.as_ref().map(point_id_to_string).unwrap_or_default();

    let payload = if payload.is_empty() {
        None
    } else {
        let mut map = Payload::new();
        for (k, v) in payload {
            map.insert(k.clone(), proto_value_to_json_value(v));
        }
        Some(map)
    };

    let mut vector = None;
    let mut data = None;
    if let Some(vectors) = vectors {
        match vectors.vectors_options.as_ref() {
            Some(proto::vectors::VectorsOptions::Vector(vec)) => vector = Some(vec.data.clone()),
            Some(proto::vectors::VectorsOptions::Vectors(named)) => {
                if let Some(sparse) = named.vectors.get(SPARSE_VECTOR_NAME) {
                    if let Some(indices) = &sparse.indices {
                        data = Some(VectorData::sparse(
                            indices.data.clone(),
                            sparse.data.clone(),
                        ));
                    }
                }
            }
            None => {}
        }
    }

    (id, payload, vector, data)
}

/// Convert a scored point into a [`SearchResult`].
///
/// `metric` is the collection's distance as resolved by the engine (`None`
/// = unknown); Euclid raw distances from Qdrant are normalized into the
/// shared "higher is better" similarity contract here.
pub fn scored_point_from_proto(
    point: proto::ScoredPoint,
    metric: Option<DistanceMetric>,
) -> SearchResult {
    let (id, payload, vector, data) = extract_point_core(&point.id, &point.payload, &point.vectors);
    let mut vectors = std::collections::BTreeMap::new();
    if let Some(data) = data.clone() {
        vectors.insert(DEFAULT_VECTOR_NAME.to_string(), data);
    } else if let Some(vector) = vector.clone() {
        vectors.insert(DEFAULT_VECTOR_NAME.to_string(), VectorData::Dense(vector));
    }
    SearchResult {
        id: id.into(),
        score: inbound_result_score(metric, point.score),
        payload,
        vector,
        data,
        vectors,
    }
}

pub fn retrieved_point_from_proto(point: proto::RetrievedPoint) -> VectorPoint {
    let (id, payload, vector, data) = extract_point_core(&point.id, &point.payload, &point.vectors);
    let mut vectors = std::collections::BTreeMap::new();
    if let Some(data) = data {
        vectors.insert(DEFAULT_VECTOR_NAME.to_string(), data);
    } else {
        vectors.insert(
            DEFAULT_VECTOR_NAME.to_string(),
            VectorData::Dense(vector.unwrap_or_default()),
        );
    }
    VectorPoint {
        id: id.into(),
        vectors,
        payload,
    }
}

fn point_id_to_string(id: &proto::PointId) -> String {
    match &id.point_id_options {
        Some(proto::point_id::PointIdOptions::Num(n)) => n.to_string(),
        Some(proto::point_id::PointIdOptions::Uuid(u)) => u.clone(),
        None => String::new(),
    }
}

/// Build a gRPC search request.
///
/// `metric` is the collection's distance as resolved by the engine (`None` =
/// unknown); Euclid similarity thresholds are converted into Qdrant's raw
/// distance upper bounds here.
///
/// Filter translation failures propagate: a request that cannot carry its
/// authorization constraints must fail instead of silently running unfiltered.
pub fn search_query_to_proto(
    collection: &str,
    query: &SearchQuery,
    metric: Option<DistanceMetric>,
) -> Result<proto::SearchPoints, VectorClientError> {
    let filter = match query.filter.as_ref() {
        Some(filter) => super::filter::filter_to_proto(filter)?,
        None => None,
    };

    let extracted = extract_search_params(query);

    let score_threshold = extracted
        .score_threshold
        .and_then(|threshold| outbound_score_threshold(metric, threshold));

    let params = proto::SearchParams {
        hnsw_ef: extracted.hnsw_ef.map(|v| v as u64),
        exact: None,
        quantization: None,
        indexed_only: None,
    };

    let first_data = query.vectors.first().map(|target| &target.data);
    let (query_vector, sparse_indices, vector_name) = match first_data {
        Some(VectorData::Sparse { indices, values }) => (
            values.clone(),
            Some(proto::SparseIndices {
                data: indices.clone(),
            }),
            Some(SPARSE_VECTOR_NAME.to_string()),
        ),
        Some(VectorData::Dense(vector)) => (vector.clone(), None, None),
        _ => (Vec::new(), None, None),
    };

    Ok(proto::SearchPoints {
        collection_name: collection.to_string(),
        vector: query_vector,
        filter,
        limit: extracted.limit as u64,
        with_payload: Some(proto::WithPayloadSelector {
            selector_options: Some(proto::with_payload_selector::SelectorOptions::Enable(
                query.with_payload.unwrap_or(DEFAULT_WITH_PAYLOAD),
            )),
        }),
        params: Some(params),
        score_threshold,
        offset: query.offset.map(|v| v as u64),
        with_vectors: Some(proto::WithVectorsSelector {
            selector_options: Some(proto::with_vectors_selector::SelectorOptions::Enable(
                query.with_vector.unwrap_or(false),
            )),
        }),
        read_consistency: None,
        timeout: None,
        shard_key_selector: None,
        sparse_indices,
        vector_name,
    })
}

fn distance_from_proto(d: i32) -> DistanceMetric {
    match proto::Distance::try_from(d) {
        Ok(proto::Distance::Cosine) => DistanceMetric::Cosine,
        Ok(proto::Distance::Euclid) => DistanceMetric::Euclid,
        Ok(proto::Distance::Dot) => DistanceMetric::Dot,
        Ok(proto::Distance::Manhattan) => DistanceMetric::Manhattan,
        _ => DistanceMetric::Cosine,
    }
}

fn extract_vector_config(cfg: &proto::CollectionConfig) -> (usize, DistanceMetric) {
    cfg.params
        .as_ref()
        .and_then(|params| params.vectors_config.as_ref())
        .and_then(|vc| vc.config.as_ref())
        .and_then(|c| match c {
            proto::vectors_config::Config::Params(params) => {
                Some((params.size as usize, distance_from_proto(params.distance)))
            }
            _ => None,
        })
        .unwrap_or((1536, DistanceMetric::Cosine))
}

fn hnsw_config_from_proto(diff: Option<&proto::HnswConfigDiff>) -> Option<HnswConfig> {
    diff.map(|hnsw| HnswConfig {
        m: hnsw.m.unwrap_or_default() as usize,
        ef_construct: hnsw.ef_construct.unwrap_or_default() as usize,
        full_scan_threshold: hnsw.full_scan_threshold.map(|v| v as usize),
        max_indexing_threads: hnsw.max_indexing_threads.map(|v| v as usize),
        on_disk: hnsw.on_disk,
        payload_m: hnsw.payload_m.map(|v| v as usize),
        ..HnswConfig::default()
    })
}

fn quantization_config_from_proto(
    config: Option<&proto::QuantizationConfig>,
) -> Option<QuantizationConfig> {
    let quantization = config?.quantization.as_ref()?;
    let quant_type = match quantization {
        proto::quantization_config::Quantization::Scalar(scalar) => QuantizationType::Scalar {
            quantile: scalar.quantile,
            always_ram: scalar.always_ram,
        },
        proto::quantization_config::Quantization::Product(product) => {
            let compression = match product.compression() {
                proto::CompressionRatio::X8 => CompressionRatio::X8,
                proto::CompressionRatio::X16 => CompressionRatio::X16,
                proto::CompressionRatio::X32 => CompressionRatio::X32,
                proto::CompressionRatio::X64 => CompressionRatio::X64,
                _ => CompressionRatio::X4,
            };
            QuantizationType::Product {
                compression,
                always_ram: product.always_ram,
            }
        }
        proto::quantization_config::Quantization::Binary(binary) => QuantizationType::Binary {
            always_ram: binary.always_ram,
        },
    };
    Some(QuantizationConfig { quant_type })
}

/// Rebuild collection configuration from the server-reported info.
///
/// Reads back everything the server exposes so config-conflict checks run on
/// real data instead of defaults.
pub fn collection_info_from_proto(
    info: proto::CollectionInfo,
    name: &str,
) -> Result<CollectionInfo, VectorClientError> {
    let status = match info.status() {
        proto::CollectionStatus::Green => CollectionStatus::Green,
        proto::CollectionStatus::Yellow => CollectionStatus::Yellow,
        proto::CollectionStatus::Red => CollectionStatus::Red,
        _ => CollectionStatus::Grey,
    };

    let (vector_size, distance) = info
        .config
        .as_ref()
        .map(extract_vector_config)
        .unwrap_or((1536, DistanceMetric::Cosine));

    let proto_config = info.config.as_ref();
    let params = proto_config.and_then(|c| c.params.as_ref());
    // Qdrant indexes with HNSW; reflect that instead of reporting "unknown".
    let index = match hnsw_config_from_proto(proto_config.and_then(|c| c.hnsw_config.as_ref())) {
        Some(hnsw) => IndexConfig::Hnsw(hnsw),
        None => IndexConfig::Hnsw(HnswConfig::default()),
    };
    // Vector-level `on_disk` lives inside the vectors config, not the
    // collection params block.
    let vectors_on_disk = params
        .and_then(|p| p.vectors_config.as_ref())
        .and_then(|vectors| match vectors.config.as_ref() {
            Some(proto::vectors_config::Config::Params(vector_params)) => vector_params.on_disk,
            _ => None,
        });
    let optimizers = proto_config
        .and_then(|c| c.optimizer_config.as_ref())
        .map(|o| OptimizersHints {
            deleted_threshold: o.deleted_threshold,
            vacuum_min_vector_number: o.vacuum_min_vector_number,
            default_segment_number: o.default_segment_number,
            max_segment_size: o.max_segment_size,
            memmap_threshold: o.memmap_threshold,
            indexing_threshold: o.indexing_threshold,
            flush_interval_sec: o.flush_interval_sec,
            max_optimization_threads: o.max_optimization_threads,
        });
    let wal = proto_config
        .and_then(|c| c.wal_config.as_ref())
        .map(|w| WalHints {
            wal_capacity_mb: w.wal_capacity_mb,
            wal_segments_ahead: w.wal_segments_ahead,
        });
    let strict_mode_enabled = proto_config
        .and_then(|c| c.strict_mode_config.as_ref())
        .and_then(|s| s.enabled);
    let storage_hints = (optimizers.is_some() || wal.is_some() || strict_mode_enabled.is_some())
        .then(|| StorageHints {
            optimizers,
            wal,
            strict_mode_enabled,
        });
    let config = CollectionConfig {
        vector_size,
        distance,
        kind: VectorKind::Dense,
        vectors: std::collections::BTreeMap::from([(
            DEFAULT_VECTOR_NAME.to_string(),
            VectorSpaceConfig::dense(vector_size, distance),
        )]),
        multi_config: None,
        index,
        quantization_config: quantization_config_from_proto(
            proto_config.and_then(|c| c.quantization_config.as_ref()),
        ),
        replication_factor: params.and_then(|p| p.replication_factor.map(|v| v as usize)),
        write_consistency_factor: params
            .and_then(|p| p.write_consistency_factor.map(|v| v as usize)),
        on_disk_payload: params.map(|p| p.on_disk_payload),
        shard_number: params.map(|p| p.shard_number as usize),
        // Qdrant has no live-point admission cap concept; None = no cap.
        // Qdrant reports no byte quotas either.
        max_points: None,
        soft_bytes: None,
        max_bytes: None,
        vectors_on_disk,
        storage_hints,
    };

    Ok(CollectionInfo {
        name: name.to_string(),
        vector_count: info.vectors_count.unwrap_or(0),
        indexed_vector_count: info.indexed_vectors_count.unwrap_or(0),
        points_count: info.points_count.unwrap_or(0),
        segments_count: info.segments_count,
        config,
        status,
        index: None,
        // The remote service does not report an index memory estimate.
        memory_bytes: 0,
        quota_soft_bytes: None,
        quota_hard_bytes: None,
        quota_soft_exceeded: false,
    })
}

pub fn payload_schema_type_to_field_type(schema: PayloadSchemaType) -> proto::FieldType {
    match schema {
        PayloadSchemaType::Keyword => proto::FieldType::Keyword,
        PayloadSchemaType::Integer => proto::FieldType::Integer,
        PayloadSchemaType::Float => proto::FieldType::Float,
        PayloadSchemaType::Text => proto::FieldType::Text,
        PayloadSchemaType::Bool => proto::FieldType::Bool,
        PayloadSchemaType::Geo => proto::FieldType::Geo,
        PayloadSchemaType::Datetime => proto::FieldType::Datetime,
    }
}

pub fn payload_schema_type_from_proto(data_type: i32) -> PayloadSchemaType {
    let dt = proto::PayloadSchemaType::try_from(data_type)
        .unwrap_or(proto::PayloadSchemaType::UnknownType);
    match dt {
        proto::PayloadSchemaType::Keyword => PayloadSchemaType::Keyword,
        proto::PayloadSchemaType::Integer => PayloadSchemaType::Integer,
        proto::PayloadSchemaType::Float => PayloadSchemaType::Float,
        proto::PayloadSchemaType::Text => PayloadSchemaType::Text,
        proto::PayloadSchemaType::Bool => PayloadSchemaType::Bool,
        proto::PayloadSchemaType::Geo => PayloadSchemaType::Geo,
        proto::PayloadSchemaType::Datetime => PayloadSchemaType::Datetime,
        _ => PayloadSchemaType::Keyword,
    }
}
