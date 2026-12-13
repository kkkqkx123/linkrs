/**
 * Mock handlers for the remaining management endpoints: sync outbox, config
 * items, batch jobs, import status, migration, vector and fulltext indexes,
 * functions and schema versions.
 *
 * Anything the studio can mutate (batch items, vector indexes, outbox backlog,
 * config values) is applied to the store so the pages show the effect instead
 * of a frozen "completed, 0 rows" payload.
 */

import { MockFailure, type MockEntry, type MockRegistry } from '../index';
import { faultFor, scenarioIsEmpty } from '../scenario';
import {
	findFulltextIndex,
	findSpace,
	findVectorIndex,
	getStore,
	isoNow,
	nowSeconds,
	nextId,
	requireSpace,
	reindexVector,
	searchFulltext,
	searchVector,
	spaceById,
	verticesOfTag,
	type BatchRecord,
} from '../store';

function sections() {
	return getStore().config;
}

function configValue(section: string, key: string): unknown {
	const bucket = sections()[section];
	return bucket === undefined ? null : (bucket[key] ?? null);
}

function setConfigValue(section: string, key: string, value: unknown): void {
	const store = getStore();
	if (!store.config[section]) store.config[section] = {};
	store.config[section][key] = value;
}

/** Resolve a vector/fulltext index by explicit name or by identity triple. */
function vectorIndexFor(body: {
	space_id?: unknown;
	tag_name?: unknown;
	field_name?: unknown;
	index_name?: unknown;
}) {
	const store = getStore();
	const name = typeof body.index_name === 'string' ? body.index_name : null;
	if (name) {
		const index = findVectorIndex(name);
		if (!index) {
			throw new MockFailure(
				404,
				'INDEX_NOT_FOUND',
				`Vector index ${name} does not exist`,
			);
		}
		return index;
	}
	const spaceId = Number(body.space_id ?? 0);
	const tagName = String(body.tag_name ?? '');
	const fieldName = String(body.field_name ?? '');
	const index = store.vector_indexes.find(
		(entry) =>
			entry.space_id === spaceId &&
			entry.tag_name === tagName &&
			entry.field_name === fieldName,
	);
	if (!index) {
		throw new MockFailure(
			404,
			'INDEX_NOT_FOUND',
			`No vector index for space ${spaceId} tag ${tagName} field ${fieldName}`,
		);
	}
	return index;
}

function applyBatchItems(batch: BatchRecord) {
	const space = findSpace(batch.space) ?? getStore().spaces[0];
	const result = {
		vertices_inserted: 0,
		edges_inserted: 0,
		vertices_updated: 0,
		edges_updated: 0,
		vertices_deleted: 0,
		edges_deleted: 0,
		errors: [] as { index: number; item_type: string; error: string }[],
	};
	batch.items.forEach((item, index) => {
		const type = String(item['type'] ?? '');
		const error = (message: string) => {
			result.errors.push({ index, item_type: type, error: message });
		};
		if (!space) {
			error('No space is available');
			return;
		}
		const properties = (item['properties'] ?? {}) as Record<string, unknown>;
		if (type === 'vertex') {
			const vid = String(item['vid'] ?? '');
			const tag = String(item['tag'] ?? '');
			if (!vid || !tag) {
				error('Vertex items need vid and tag');
				return;
			}
			const existing = space.vertices.find((vertex) => vertex.id === vid);
			if (existing) {
				Object.assign(existing.properties, properties);
				result.vertices_updated += 1;
			} else {
				space.vertices.push({ id: vid, tag, properties: { ...properties } });
				result.vertices_inserted += 1;
			}
			return;
		}
		if (type === 'update_vertex') {
			const vid = String(item['vid'] ?? '');
			const vertex = space.vertices.find((entry) => entry.id === vid);
			if (!vertex) {
				error(`Vertex ${vid} does not exist`);
				return;
			}
			Object.assign(vertex.properties, properties);
			result.vertices_updated += 1;
			return;
		}
		if (type === 'delete_vertex') {
			const vid = String(item['vid'] ?? '');
			const before = space.vertices.length;
			space.vertices = space.vertices.filter((entry) => entry.id !== vid);
			space.edges = space.edges.filter(
				(edge) => edge.src !== vid && edge.dst !== vid,
			);
			if (space.vertices.length === before)
				error(`Vertex ${vid} does not exist`);
			else result.vertices_deleted += 1;
			return;
		}
		const edgeType = String(item['edge_type'] ?? '');
		const src = String(item['src_vid'] ?? '');
		const dst = String(item['dst_vid'] ?? '');
		const rank =
			typeof item['rank'] === 'number' ? (item['rank'] as number) : 0;
		const match = space.edges.find(
			(edge) =>
				edge.src === src &&
				edge.dst === dst &&
				edge.type === edgeType &&
				edge.rank === rank,
		);
		if (type === 'edge') {
			if (!edgeType || !src || !dst) {
				error('Edge items need edge_type, src_vid and dst_vid');
				return;
			}
			if (match) {
				Object.assign(match.properties, properties);
				result.edges_updated += 1;
			} else {
				space.edges.push({
					id: `e${space.edges.length + 1}`,
					type: edgeType,
					src,
					dst,
					rank,
					properties: { ...properties },
				});
				result.edges_inserted += 1;
			}
			return;
		}
		if (type === 'update_edge') {
			if (!match) {
				error(`Edge ${src} -> ${dst} of ${edgeType} does not exist`);
				return;
			}
			Object.assign(match.properties, properties);
			result.edges_updated += 1;
			return;
		}
		if (type === 'delete_edge') {
			const before = space.edges.length;
			space.edges = space.edges.filter(
				(edge) =>
					!(
						edge.src === src &&
						edge.dst === dst &&
						edge.type === edgeType &&
						edge.rank === rank
					),
			);
			if (space.edges.length === before) {
				error(`Edge ${src} -> ${dst} of ${edgeType} does not exist`);
			} else {
				result.edges_deleted += 1;
			}
			return;
		}
		error(`Unknown batch item type ${type}`);
	});
	const store = getStore();
	for (const index of store.vector_indexes) {
		if (space && index.space_id === store.spaces.indexOf(space) + 1) {
			reindexVector(index, space);
		}
	}
	return result;
}

export const managementHandlers: MockRegistry = {
	'GET /v1/sync/outbox/diagnostics': (() => {
		const outbox = getStore().outbox;
		return {
			frontier_lag: outbox.frontier_lag,
			degraded: outbox.degraded_ranges.length,
			dead_letters: outbox.dead_letters.length,
		};
	}) satisfies MockEntry,

	'GET /v1/sync/outbox/dead_letters': (() => ({
		dead_letters: getStore().outbox.dead_letters,
	})) satisfies MockEntry,

	'POST /v1/sync/outbox/requeue': (() => {
		const outbox = getStore().outbox;
		const requeued = outbox.dead_letters.length;
		outbox.dead_letters = [];
		outbox.dead_lettered = 0;
		outbox.pending += requeued;
		return { requeued };
	}) satisfies MockEntry,

	'POST /v1/sync/outbox/retry': (() => {
		const outbox = getStore().outbox;
		const delivered = outbox.pending;
		outbox.pending = 0;
		outbox.retries += delivered;
		return { delivered };
	}) satisfies MockEntry,

	'GET /v1/sync/outbox/degraded_ranges': (() => ({
		degraded_ranges: getStore().outbox.degraded_ranges,
	})) satisfies MockEntry,

	'POST /v1/sync/outbox/degraded/clear': (() => {
		getStore().outbox.degraded_ranges = [];
		return { cleared: true };
	}) satisfies MockEntry,

	'POST /v1/sync/outbox/retention/run': (() => {
		const outbox = getStore().outbox;
		outbox.retention_lsn += 1;
		return { pruned: 0, archived: 0, retention_lsn: outbox.retention_lsn };
	}) satisfies MockEntry,

	'GET /v1/sync/outbox/retention/status': (() => ({
		retention_lsn: getStore().outbox.retention_lsn,
	})) satisfies MockEntry,

	'GET /v1/config/{section}/{key}': ((ctx) => ({
		section: String(ctx.path.section ?? ''),
		key: String(ctx.path.key ?? ''),
		value: configValue(
			String(ctx.path.section ?? ''),
			String(ctx.path.key ?? ''),
		),
	})) satisfies MockEntry,

	'PUT /v1/config/{section}/{key}': ((ctx) => {
		const body = (ctx.body ?? {}) as { value?: unknown };
		setConfigValue(
			String(ctx.path.section ?? ''),
			String(ctx.path.key ?? ''),
			body.value ?? null,
		);
		return {
			section: String(ctx.path.section ?? ''),
			key: String(ctx.path.key ?? ''),
			value: body.value ?? null,
			success: true,
		};
	}) satisfies MockEntry,

	'DELETE /v1/config/{section}/{key}': ((ctx) => {
		const store = getStore();
		const section = String(ctx.path.section ?? '');
		const key = String(ctx.path.key ?? '');
		const fallback = store.config_defaults[section]?.[key] ?? null;
		setConfigValue(section, key, fallback);
		return { section, key, value: fallback, success: true };
	}) satisfies MockEntry,

	'POST /v1/batch': ((ctx) => {
		const body = (ctx.body ?? {}) as {
			space_id?: unknown;
			batch_type?: unknown;
		};
		const space = spaceById(Number(body.space_id ?? 1)) ?? getStore().spaces[0];
		const batch: BatchRecord = {
			batch_id: `mock-batch-${nextId('batch')}`,
			space: space?.name ?? '',
			batch_type: String(body.batch_type ?? 'insert'),
			status: 'created',
			items: [],
			created_at: isoNow(),
			updated_at: isoNow(),
			result: null,
		};
		getStore().batches.push(batch);
		return {
			batch_id: batch.batch_id,
			status: batch.status,
			created_at: batch.created_at,
		};
	}) satisfies MockEntry,

	'GET /v1/batch/{id}': ((ctx) => {
		const batch = requireBatch(String(ctx.path.id ?? ''));
		const processed = batch.result === null ? 0 : batch.items.length;
		return {
			batch_id: batch.batch_id,
			status: batch.status,
			progress: {
				total: batch.items.length,
				processed,
				succeeded:
					batch.result === null
						? 0
						: batch.items.length - (batch.result['errors'] as unknown[]).length,
				failed:
					batch.result === null
						? 0
						: (batch.result['errors'] as unknown[]).length,
				buffered: batch.status === 'created' ? batch.items.length : 0,
			},
			created_at: batch.created_at,
			updated_at: batch.updated_at,
		};
	}) satisfies MockEntry,

	'POST /v1/batch/{id}/items': ((ctx) => {
		const batch = requireBatch(String(ctx.path.id ?? ''));
		if (batch.status !== 'created') {
			throw new MockFailure(
				409,
				'INVALID_BATCH_STATE',
				`Batch ${batch.batch_id} is ${batch.status}`,
			);
		}
		const body = (ctx.body ?? {}) as { items?: unknown };
		const items = Array.isArray(body.items)
			? (body.items as Record<string, unknown>[])
			: [];
		batch.items.push(...items);
		batch.updated_at = isoNow();
		return {
			accepted: items.length,
			buffered: items.length,
			total_buffered: batch.items.length,
		};
	}) satisfies MockEntry,

	'POST /v1/batch/{id}/execute': ((ctx) => {
		const batch = requireBatch(String(ctx.path.id ?? ''));
		if (batch.status !== 'created') {
			throw new MockFailure(
				409,
				'INVALID_BATCH_STATE',
				`Batch ${batch.batch_id} is ${batch.status}`,
			);
		}
		batch.status = 'running';
		const result = applyBatchItems(batch);
		batch.status = 'completed';
		batch.result = result as unknown as Record<string, unknown>;
		batch.updated_at = isoNow();
		return {
			batch_id: batch.batch_id,
			status: batch.status,
			result,
			completed_at: batch.updated_at,
		};
	}) satisfies MockEntry,

	'POST /v1/batch/{id}/cancel': ((ctx) => {
		const batch = requireBatch(String(ctx.path.id ?? ''));
		if (batch.status === 'created' || batch.status === 'running') {
			batch.status = 'cancelled';
			batch.updated_at = isoNow();
		}
		return { batch_id: batch.batch_id, status: batch.status };
	}) satisfies MockEntry,

	'DELETE /v1/batch/{id}': ((ctx) => {
		const id = String(ctx.path.id ?? '');
		const store = getStore();
		store.batches = store.batches.filter((batch) => batch.batch_id !== id);
		return { success: true };
	}) satisfies MockEntry,

	'GET /v1/import/{id}': ((ctx) => {
		const id = String(ctx.path.id ?? '');
		const record = getStore().imports.find((entry) => entry.job_id === id);
		if (!record) {
			throw new MockFailure(
				404,
				'IMPORT_NOT_FOUND',
				`Import job ${id} does not exist`,
			);
		}
		return { ...record };
	}) satisfies MockEntry,

	'POST /v1/migration/plan/{space}/{label}': ((ctx) => {
		const space = requireSpace(String(ctx.path.space ?? ''));
		const label = String(ctx.path.label ?? '');
		return {
			plan_json: JSON.stringify({ space: space.name, label, steps: [] }),
			safety_level: 'safe',
			estimated_rows: space.vertices.length,
			steps: [],
		};
	}) satisfies MockEntry,

	'POST /v1/migration/execute': ((ctx) => {
		const body = (ctx.body ?? {}) as { space?: unknown; label?: unknown };
		const space = findSpace(
			typeof body.space === 'string' ? body.space : undefined,
		);
		const rows = space?.vertices.length ?? 0;
		getStore().imports.push({
			job_id: `migration-${nowSeconds()}`,
			space: space?.name ?? '',
			status: 'completed',
			rows_imported: rows,
			rows_failed: 0,
			started_at: isoNow(-1000),
			completed_at: isoNow(),
		});
		return {
			success: true,
			steps_completed: 1,
			rows_migrated: rows,
			errors: [],
		};
	}) satisfies MockEntry,

	'POST /v1/migration/rollback': (() => ({
		success: true,
		steps_completed: 1,
		rows_migrated: 0,
		errors: [],
	})) satisfies MockEntry,

	'POST /v1/migration/dry-run': ((ctx) => {
		const body = (ctx.body ?? {}) as { space?: unknown };
		const space = findSpace(
			typeof body.space === 'string' ? body.space : undefined,
		);
		return {
			success: true,
			steps_completed: 1,
			rows_migrated: space?.vertices.length ?? 0,
			errors: [],
		};
	}) satisfies MockEntry,

	'GET /v1/migration/history/{space}/{label}': ((ctx) => ({
		history: scenarioIsEmpty()
			? []
			: [
					{
						version: 1,
						status: 'completed',
						started_at: isoNow(-10000),
						finished_at: isoNow(-9000),
						rows_migrated:
							findSpace(String(ctx.path.space ?? ''))?.vertices.length ?? 0,
					},
				],
	})) satisfies MockEntry,

	'GET /v1/migration/status/{space}/{label}': (() => ({
		status: scenarioIsEmpty() ? 'idle' : 'completed',
		current_version: 1,
		target_version: 1,
	})) satisfies MockEntry,

	'GET /v1/vector/indexes': (() => {
		const indexes = getStore().vector_indexes.map((index) => ({
			name: index.name,
			space_id: index.space_id,
			tag_name: index.tag_name,
			field_name: index.field_name,
			vector_size: index.vector_size,
			distance: index.distance,
			points_count: index.points.length,
			status: index.status,
		}));
		return { count: indexes.length, indexes };
	}) satisfies MockEntry,

	'GET /v1/vector/indexes/{space_id}/{tag_name}/{field_name}': ((ctx) => {
		const spaceId = Number(ctx.path.space_id ?? 0);
		const tagName = String(ctx.path.tag_name ?? '');
		const fieldName = String(ctx.path.field_name ?? '');
		const index = getStore().vector_indexes.find(
			(entry) =>
				entry.space_id === spaceId &&
				entry.tag_name === tagName &&
				entry.field_name === fieldName,
		);
		return index
			? {
					exists: true,
					name: index.name,
					vector_size: index.vector_size,
					distance: index.distance,
					points_count: index.points.length,
				}
			: { exists: false };
	}) satisfies MockEntry,

	'POST /v1/vector/indexes': ((ctx) => {
		const fault = faultFor('schema');
		if (fault) throw new MockFailure(fault.status, fault.code, fault.message);
		const body = (ctx.body ?? {}) as {
			space_id?: unknown;
			tag_name?: unknown;
			field_name?: unknown;
			vector_size?: unknown;
			distance?: unknown;
		};
		const spaceId = Number(body.space_id ?? 1);
		const space = spaceById(spaceId);
		if (!space) {
			throw new MockFailure(
				404,
				'SPACE_NOT_FOUND',
				`Space ${spaceId} does not exist`,
			);
		}
		const tagName = String(body.tag_name ?? '');
		const fieldName = String(body.field_name ?? '');
		if (!space.tags.some((tag) => tag.name === tagName)) {
			throw new MockFailure(
				404,
				'TAG_NOT_FOUND',
				`Tag ${tagName} does not exist`,
			);
		}
		const existing = getStore().vector_indexes.find(
			(entry) =>
				entry.space_id === spaceId &&
				entry.tag_name === tagName &&
				entry.field_name === fieldName,
		);
		if (existing) {
			throw new MockFailure(409, 'INDEX_EXISTS', 'Vector index already exists');
		}
		const index = {
			name: `space_vec_${getStore().vector_indexes.length + 1}`,
			space_id: spaceId,
			tag_name: tagName,
			field_name: fieldName,
			vector_size: Number(body.vector_size ?? 8) || 8,
			distance: String(body.distance ?? 'Cosine'),
			status: 'green',
			points: [],
		};
		reindexVector(index, space);
		getStore().vector_indexes.push(index);
		return {
			success: true,
			name: index.name,
			points_count: index.points.length,
		};
	}) satisfies MockEntry,

	'DELETE /v1/vector/indexes/{space_id}/{tag_name}/{field_name}': ((ctx) => {
		const spaceId = Number(ctx.path.space_id ?? 0);
		const tagName = String(ctx.path.tag_name ?? '');
		const fieldName = String(ctx.path.field_name ?? '');
		const store = getStore();
		const before = store.vector_indexes.length;
		store.vector_indexes = store.vector_indexes.filter(
			(entry) =>
				!(
					entry.space_id === spaceId &&
					entry.tag_name === tagName &&
					entry.field_name === fieldName
				),
		);
		if (store.vector_indexes.length === before) {
			throw new MockFailure(
				404,
				'INDEX_NOT_FOUND',
				'Vector index does not exist',
			);
		}
		return { success: true };
	}) satisfies MockEntry,

	'POST /v1/vector/search': ((ctx) => {
		const body = (ctx.body ?? {}) as {
			space_id?: unknown;
			tag_name?: unknown;
			field_name?: unknown;
			query_vector?: unknown;
			limit?: unknown;
		};
		const index = vectorIndexFor(body);
		const vector = Array.isArray(body.query_vector)
			? body.query_vector.map(Number).filter((value) => Number.isFinite(value))
			: null;
		const results = searchVector({
			index,
			vector,
			text: null,
			limit: Number(body.limit ?? 10) || 10,
		});
		return {
			count: results.length,
			results: results.map((hit) => ({
				doc_id: hit.doc_id,
				score: hit.score,
				payload: hit.payload,
			})),
			took_ms: 1,
		};
	}) satisfies MockEntry,

	'POST /v1/vector/scroll': ((ctx) => {
		const body = (ctx.body ?? {}) as {
			offset?: unknown;
			limit?: unknown;
			space_id?: unknown;
			tag_name?: unknown;
			field_name?: unknown;
		};
		const index = vectorIndexFor(body);
		const offset = Number(body.offset ?? 0) || 0;
		const limit = Number(body.limit ?? 10) || 10;
		const points = index.points.slice(offset, offset + limit).map((point) => ({
			doc_id: point.doc_id,
			payload: point.payload,
			vector: point.vector,
		}));
		const nextOffset = offset + points.length;
		return {
			points,
			next_offset: nextOffset < index.points.length ? nextOffset : null,
		};
	}) satisfies MockEntry,

	'GET /v1/vector/{space_id}/{tag_name}/{field_name}/count': ((ctx) => ({
		count: vectorIndexFor({
			space_id: Number(ctx.path.space_id ?? 0),
			tag_name: String(ctx.path.tag_name ?? ''),
			field_name: String(ctx.path.field_name ?? ''),
		}).points.length,
	})) satisfies MockEntry,

	'GET /v1/vector/{space_id}/{tag_name}/{field_name}/{point_id}': ((ctx) => {
		const index = vectorIndexFor({
			space_id: Number(ctx.path.space_id ?? 0),
			tag_name: String(ctx.path.tag_name ?? ''),
			field_name: String(ctx.path.field_name ?? ''),
		});
		const point = index.points.find(
			(entry) => entry.doc_id === String(ctx.path.point_id ?? ''),
		);
		if (!point) {
			throw new MockFailure(
				404,
				'POINT_NOT_FOUND',
				'Vector point does not exist',
			);
		}
		return {
			point_id: point.doc_id,
			payload: point.payload,
			vector: point.vector,
		};
	}) satisfies MockEntry,

	'PUT /v1/vector/payload': ((ctx) => {
		const body = (ctx.body ?? {}) as {
			point_id?: unknown;
			payload?: unknown;
			space_id?: unknown;
			tag_name?: unknown;
			field_name?: unknown;
		};
		const index = vectorIndexFor(body);
		const point = index.points.find(
			(entry) => entry.doc_id === String(body.point_id ?? ''),
		);
		if (!point) {
			throw new MockFailure(
				404,
				'POINT_NOT_FOUND',
				'Vector point does not exist',
			);
		}
		point.payload = {
			...(point.payload ?? {}),
			...(body.payload as Record<string, unknown> | undefined),
		};
		return { success: true };
	}) satisfies MockEntry,

	'PUT /v1/vector/payload/fields': ((ctx) => {
		const body = (ctx.body ?? {}) as {
			point_id?: unknown;
			fields?: unknown;
			space_id?: unknown;
			tag_name?: unknown;
			field_name?: unknown;
		};
		const index = vectorIndexFor(body);
		const point = index.points.find(
			(entry) => entry.doc_id === String(body.point_id ?? ''),
		);
		if (!point) {
			throw new MockFailure(
				404,
				'POINT_NOT_FOUND',
				'Vector point does not exist',
			);
		}
		point.payload = {
			...(point.payload ?? {}),
			...(body.fields as Record<string, unknown> | undefined),
		};
		return { success: true };
	}) satisfies MockEntry,

	'POST /v1/vector/payload/delete': ((ctx) => {
		const body = (ctx.body ?? {}) as {
			point_id?: unknown;
			fields?: unknown;
			space_id?: unknown;
			tag_name?: unknown;
			field_name?: unknown;
		};
		const index = vectorIndexFor(body);
		const point = index.points.find(
			(entry) => entry.doc_id === String(body.point_id ?? ''),
		);
		if (point) {
			const keys = Array.isArray(body.fields) ? body.fields.map(String) : [];
			for (const key of keys) delete point.payload?.[key];
		}
		return { success: true };
	}) satisfies MockEntry,

	'POST /v1/vector/indexes/rebuild': ((ctx) => {
		const body = (ctx.body ?? {}) as {
			space_id?: unknown;
			tag_name?: unknown;
			field_name?: unknown;
		};
		const index = vectorIndexFor(body);
		const space = spaceById(index.space_id);
		if (space) reindexVector(index, space);
		return {
			rebuild_id: `mock-vector-rebuild-${nowSeconds()}`,
			status: 'completed',
			points_count: index.points.length,
		};
	}) satisfies MockEntry,

	'GET /v1/vector/rebuilds/{id}': ((ctx) => ({
		rebuild_id: String(ctx.path.id ?? ''),
		status: 'completed',
	})) satisfies MockEntry,

	'POST /v1/vector/indexes/clear': (() => {
		getStore().vector_indexes = [];
		return { ok: true };
	}) satisfies MockEntry,

	'GET /v1/fulltext/indexes': (() => ({
		indexes: getStore().fulltext_indexes.map((index) => ({
			name: index.name,
			space_id: index.space_id,
			tag_name: index.tag_name,
			field_name: index.field_name,
		})),
	})) satisfies MockEntry,

	'POST /v1/fulltext/search': ((ctx) => {
		const body = (ctx.body ?? {}) as {
			index_name?: unknown;
			space_id?: unknown;
			tag_name?: unknown;
			field_name?: unknown;
			query?: unknown;
			limit?: unknown;
		};
		const name = typeof body.index_name === 'string' ? body.index_name : '';
		const index =
			(name ? findFulltextIndex(name) : undefined) ??
			getStore().fulltext_indexes.find(
				(entry) =>
					entry.space_id === Number(body.space_id ?? 0) &&
					entry.tag_name === String(body.tag_name ?? '') &&
					entry.field_name === String(body.field_name ?? ''),
			);
		if (!index) {
			throw new MockFailure(
				404,
				'INDEX_NOT_FOUND',
				'Fulltext index does not exist',
			);
		}
		const space = spaceById(index.space_id) ?? getStore().spaces[0];
		const results = searchFulltext({
			index,
			space,
			text: String(body.query ?? ''),
			limit: Number(body.limit ?? 10) || 10,
		});
		return { results, total_hits: results.length };
	}) satisfies MockEntry,

	'GET /v1/fulltext/indexes/inconsistent': (() => ({
		indexes: [],
	})) satisfies MockEntry,

	'POST /v1/fulltext/indexes/rebuild': ((ctx) => {
		const body = (ctx.body ?? {}) as { index_name?: unknown };
		const name = typeof body.index_name === 'string' ? body.index_name : '';
		const index = name
			? findFulltextIndex(name)
			: getStore().fulltext_indexes[0];
		const space = index ? spaceById(index.space_id) : undefined;
		return {
			rebuild_id: `mock-fulltext-rebuild-${nowSeconds()}`,
			status: 'completed',
			docs_indexed:
				index && space ? verticesOfTag(space, index.tag_name).length : 0,
		};
	}) satisfies MockEntry,

	'GET /v1/fulltext/rebuilds/{id}': ((ctx) => ({
		rebuild_id: String(ctx.path.id ?? ''),
		status: 'completed',
	})) satisfies MockEntry,

	'POST /v1/fulltext/indexes/clear': ((ctx) => {
		const body = (ctx.body ?? {}) as { index_name?: unknown };
		const name = typeof body.index_name === 'string' ? body.index_name : '';
		getStore().fulltext_indexes = getStore().fulltext_indexes.filter(
			(index) => index.name !== name,
		);
		return { ok: true };
	}) satisfies MockEntry,

	'GET /v1/functions': (() => ({
		functions: [
			{
				name: 'score',
				function_type: 'custom',
				parameters: [{ name: 'value', type: 'DOUBLE' }],
				return_type: 'DOUBLE',
				description: 'Mock scoring function',
			},
		],
	})) satisfies MockEntry,

	'GET /v1/functions/{name}': ((ctx) => ({
		name: String(ctx.path.name ?? ''),
		function_type: 'custom',
		parameters: [{ name: 'value', type: 'DOUBLE' }],
		return_type: 'DOUBLE',
		description: 'Mock scoring function',
	})) satisfies MockEntry,

	'POST /v1/functions': ((ctx) => {
		const body = (ctx.body ?? {}) as { name?: unknown };
		return { success: true, function_id: String(body.name ?? 'mock-fn') };
	}) satisfies MockEntry,

	'DELETE /v1/functions/{name}': { success: true } satisfies MockEntry,

	'GET /v1/schema/versions/{space}/{label}': (() => ({
		versions: scenarioIsEmpty()
			? []
			: [
					{ version: 1, created_at: 1735689600, description: 'initial' },
					{ version: 2, created_at: 1735776000, description: 'add age' },
				],
	})) satisfies MockEntry,

	'GET /v1/schema/changes/{space}/{label}/{from_version}/{to_version}':
		(() => ({
			changes: scenarioIsEmpty()
				? []
				: [
						{
							type: 'add_property',
							entity: 'person',
							property: 'age',
							from: null,
							to: 'INT64',
						},
					],
		})) satisfies MockEntry,

	'GET /v1/schema/breaking-changes/{space}/{label}/{from_version}/{to_version}':
		{
			has_breaking_changes: false,
			changes: [],
			recommendation: '',
		} satisfies MockEntry,
};

function requireBatch(id: string): BatchRecord {
	const batch = getStore().batches.find((entry) => entry.batch_id === id);
	if (!batch) {
		throw new MockFailure(404, 'BATCH_NOT_FOUND', `Batch ${id} does not exist`);
	}
	return batch;
}
