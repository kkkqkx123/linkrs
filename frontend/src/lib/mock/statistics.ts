/**
 * Monitoring payload builders for the preview backend.
 *
 * Payloads are typed against the generated OpenAPI contract, so field drift is
 * caught at compile time. Counters that the studio can actually change —
 * spaces, vertices, edges, transactions, running queries, outbox backlog — are
 * derived from the in-memory store instead of being frozen numbers.
 */

import type { components } from '$lib/api/schema';
import { activeTransactions, getStore, transactionBytes } from './store';

type OverviewResponse = components['schemas']['OverviewResponse'];
type SystemResourceResponse = components['schemas']['SystemResourceResponse'];
type DatabaseOverviewResponse =
	components['schemas']['DatabaseOverviewResponse'];
type QueryStatsResponse = components['schemas']['QueryStatsResponse'];
type SearchStatsResponse = components['schemas']['SearchStatsResponse'];
type TransactionOutcomes = components['schemas']['TransactionOutcomes'];
type TransactionResources = components['schemas']['TransactionResources'];

const LATENCY = { avg: 1450, p50: 950, p95: 3400, p99: 7800 };

function primarySpace() {
	return getStore().spaces[0];
}

export function systemResources(): SystemResourceResponse {
	const store = getStore();
	return {
		connections: {
			active: store.sessions.length,
			max: 256,
			total: 148,
		},
		cpu_usage_percent: 32.5,
		data_dir_size_bytes: 429496729600,
		max_file_descriptors: 65535,
		memory_usage: { total_bytes: 34359738368, used_bytes: 12345678901 },
		process_memory_bytes: 2147483648,
		uptime_secs: 863100,
		wal_dir_size_bytes: 67108864,
	};
}

export function databaseOverview(): DatabaseOverviewResponse {
	const store = getStore();
	const space = primarySpace();
	return {
		performance: {
			active_queries: store.queries.filter(
				(query) => query.status === 'running',
			).length,
			avg_latency_ms: 1.8,
			cache_hit_rate: 0.93,
			cache_hit_rate_source: 'query_cache',
			error_total: 4,
			latency_percentiles_us: LATENCY,
			queries_per_second: 142.6,
			query_cache_size: 512,
			total_queries: 918273,
		},
		search: {
			avg_latency_ms: 4.2,
			cache_hit_count: 36480,
			cache_hit_rate: 0.81,
			cache_miss_count: 8541,
			total_delete_operations: 42,
			total_errors: 0,
			total_index_operations: 1210,
			total_queries: 45021,
		},
		spaces: {
			count: store.spaces.length,
			total_vertices: space?.vertices.length ?? 0,
			total_edges: space?.edges.length ?? 0,
		},
		storage: {
			checkpoint: {
				success_count: 128,
				failure_count: 0,
				trigger_count: 128,
				avg_duration_us: 8200,
			},
			data_size_bytes: 214748364800,
			dirty_pages: 6,
			dirty_pages_total: 1024,
			fragmentation_permille: 31,
			index_size_bytes: 1073741824,
			tombstone_count: 12,
			tombstone_memory_bytes: 4096,
			total_size_bytes: 1099511627776,
			wasted_bytes: 33554432,
		},
	};
}

export function transactionMetrics(): {
	outcomes: TransactionOutcomes;
	resources: TransactionResources;
} {
	const store = getStore();
	const active = activeTransactions();
	const bytes = active.reduce(
		(total, txn) => {
			const gauges = transactionBytes(txn);
			return {
				staged: total.staged + gauges.staged_bytes,
				undo: total.undo + gauges.undo_bytes,
			};
		},
		{ staged: 0, undo: 0 },
	);
	return {
		outcomes: {
			begun: store.counters.begun,
			active: active.length,
			committed: store.counters.committed,
			aborted: store.counters.aborted + store.counters.rolled_back,
			timeout: store.counters.timeout,
			conflict: store.counters.conflict,
			disconnect: store.counters.disconnect,
			recovery_abort: store.counters.recovery_abort,
			cleanup_failure: store.counters.cleanup_failure,
		},
		resources: {
			active_statements: active.filter((txn) => txn.savepoints.length > 0)
				.length,
			active_snapshots: active.length,
			pending_writes: active.length,
			committed_frontier_lag: store.outbox.frontier_lag,
			staged_wal_bytes: bytes.staged,
			undo_bytes: bytes.undo,
			checkpoint_drain_time_ms: 8,
		},
	};
}

export function overviewSnapshot(tick = 0): OverviewResponse {
	const store = getStore();
	const origin = Math.floor(Date.now() / 1000) - 23 * 60;
	return {
		database: databaseOverview(),
		errors: { total: 4 },
		query_latency_us: LATENCY,
		storage: {
			checkpoint_failure: 0,
			checkpoint_success: 128,
			fragmentation_permille: 31,
			read_ops: 8192 + tick,
			tombstone_count: 12,
			write_ops: 4096 + tick,
		},
		sync: {
			is_running: true,
			outbox_dead_lettered: store.outbox.dead_lettered,
			outbox_pending: store.outbox.pending,
			outbox_retries: store.outbox.retries,
		},
		system: systemResources(),
		timeseries: Array.from({ length: 24 }, (_, index) => ({
			second: origin + index * 60,
			queries: 120 + ((index * 37) % 60) + tick,
			avg_latency_ms: 0.9 + ((index * 53) % 400) / 1000,
			errors: index % 6 === 0 ? 1 : 0,
		})),
		transaction: {
			active: activeTransactions().length,
			begun: store.counters.begun,
			committed: store.counters.committed,
			rolled_back: store.counters.rolled_back,
		},
	};
}

export function queryStats(): QueryStatsResponse {
	const store = getStore();
	const running = store.queries.filter((query) => query.status === 'running');
	return {
		total_queries: 918273,
		error_total: 4,
		errors_by_phase: { parse: 2, execute: 2 },
		errors_by_type: { PARSE_ERROR: 2, TIMEOUT: 2 },
		latency_percentiles_us: LATENCY,
		query_types: {
			create_queries: 120,
			delete_queries: 310,
			insert_queries: 51200,
			match_queries: 866600,
			update_queries: 43,
			fetch_queries: 500,
			go_queries: 100,
			lookup_queries: 300,
			show_queries: 100,
		},
		executor_summary: [
			{
				executor_type: 'GraphScan',
				count: 82100,
				total_time_ms: 9120,
				avg_time_ms: 0.11,
				total_rows: 1048576,
			},
			{
				executor_type: 'VarLengthExpand',
				count: 12400,
				total_time_ms: 48200,
				avg_time_ms: 3.89,
				total_rows: 512000,
			},
			{
				executor_type: 'Project',
				count: 91800,
				total_time_ms: 2210,
				avg_time_ms: 0.02,
				total_rows: 918273,
			},
		],
		slow_queries: running.map((query) => ({
			trace_id: `mock-trace-${query.query_id}`,
			query: query.query,
			duration_ms: query.duration_ms,
			session_id: query.session_id,
			status: query.status,
			started_at_secs: Math.floor(Date.now() / 1000) - 1,
			plan_node_count: 4,
			stages: {
				parse_ms: 0.4,
				plan_ms: 1.2,
				optimize_ms: 0.8,
				execute_ms: 1200,
			},
		})),
		top_patterns: [
			{
				normalized_query: 'MATCH (x:person) WHERE x.name = $1 RETURN x',
				execution_count: 40211,
				avg_duration_ms: 0.6,
				p95_duration_ms: 2.1,
				p99_duration_ms: 5.4,
				error_rate: 0.001,
				error_count: 40,
				query_type: 'MATCH',
			},
			{
				normalized_query: 'MATCH (a)-[e:knows]->(b) RETURN a, b',
				execution_count: 18204,
				avg_duration_ms: 1.2,
				p95_duration_ms: 4.8,
				p99_duration_ms: 9.9,
				error_rate: 0.003,
				error_count: 55,
				query_type: 'MATCH',
			},
		],
	};
}

export function searchStats(): SearchStatsResponse {
	return {
		search: {
			total_queries: 45021,
			avg_latency_ms: 4.2,
			total_latency_ms: 189088,
			total_errors: 0,
			total_results: 450210,
			latency_percentiles_us: LATENCY,
		},
		index: {
			avg_latency_ms: 0.8,
			total_operations: 1210,
			total_latency_ms: 968,
			total_errors: 0,
		},
		cache: { hit_count: 36480, hit_rate: 0.81, miss_count: 8541 },
		delete: {
			avg_latency_ms: 0.4,
			total_operations: 42,
			total_latency_ms: 17,
			total_errors: 0,
		},
		by_index: [
			{
				index: 'bm25-default',
				search_queries: 45021,
				avg_search_latency_ms: 4.2,
				search_latency_ms: 189088,
				search_errors: 0,
				index_operations: 1210,
				index_latency_ms: 968,
				index_errors: 0,
			},
		],
	};
}
