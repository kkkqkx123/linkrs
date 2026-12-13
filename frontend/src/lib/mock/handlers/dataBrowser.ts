/**
 * Mock handlers for the data browser endpoints
 * (`/api/v1/data/spaces/{name}/...`).
 *
 * Paging, sorting and filtering run against the store, so the browser's
 * navigation, filter panel and the optimistic edit conflict check (which
 * narrows by `id`) behave like the backend instead of always returning page 1.
 */

import {
	MockFailure,
	envelope,
	type MockEntry,
	type MockRegistry,
} from '../index';
import { compilePredicate } from '../filter';
import { faultFor, scenarioIsEmpty } from '../scenario';
import { requireSpace, type SpaceData } from '../store';
import type { MockEdge, MockVertex } from '../fixtures';

function spaceOrThrow(name: string | undefined): SpaceData {
	const fault = faultFor('data');
	if (fault) throw new MockFailure(fault.status, fault.code, fault.message);
	return requireSpace(name);
}

function readPositiveInt(value: unknown, fallback: number): number {
	const numeric = Number(value);
	return Number.isFinite(numeric) && numeric >= 0
		? Math.floor(numeric)
		: fallback;
}

function compareValues(left: unknown, right: unknown): number {
	if (left === right) return 0;
	if (left === null || left === undefined) return 1;
	if (right === null || right === undefined) return -1;
	const leftNumber = Number(left);
	const rightNumber = Number(right);
	if (
		typeof left !== 'object' &&
		typeof right !== 'object' &&
		Number.isFinite(leftNumber) &&
		Number.isFinite(rightNumber)
	) {
		return leftNumber - rightNumber;
	}
	return String(left).localeCompare(String(right));
}

function sortItems<T>(
	items: T[],
	field: string,
	descending: boolean,
	valueOf: (item: T) => Record<string, unknown>,
): T[] {
	return [...items].sort((left, right) => {
		const result = compareValues(valueOf(left)[field], valueOf(right)[field]);
		return descending ? -result : result;
	});
}

function paginate<T>(items: T[], offset: number, limit: number) {
	return {
		items: items.slice(offset, offset + limit),
		limit,
		offset,
		total: items.length,
	};
}

function vertexRow(vertex: MockVertex): Record<string, unknown> {
	return { id: vertex.id, tag: vertex.tag, properties: vertex.properties };
}

function edgeRow(edge: MockEdge): Record<string, unknown> {
	return {
		id: edge.id,
		type: edge.type,
		src: edge.src,
		dst: edge.dst,
		rank: edge.rank,
		properties: edge.properties,
	};
}

/** Filter/sort record: identity columns plus flattened properties. */
function vertexSearchRecord(vertex: MockVertex): Record<string, unknown> {
	return { id: vertex.id, tag: vertex.tag, ...vertex.properties };
}

function edgeSearchRecord(edge: MockEdge): Record<string, unknown> {
	return {
		id: edge.id,
		type: edge.type,
		src: edge.src,
		dst: edge.dst,
		rank: edge.rank,
		...edge.properties,
	};
}

export const dataBrowserHandlers: MockRegistry = {
	'GET /api/v1/data/spaces/{name}/tags/{tag_name}/vertices': ((ctx) => {
		const space = spaceOrThrow(String(ctx.path.name ?? ''));
		const tag = String(ctx.path.tag_name ?? '');
		const limit = readPositiveInt(ctx.query.limit, 50) || 50;
		const offset = readPositiveInt(ctx.query.offset, 0);
		const predicate = compilePredicate(
			typeof ctx.query.filter === 'string' ? ctx.query.filter : null,
		);
		const sortBy =
			typeof ctx.query.sort_by === 'string' ? ctx.query.sort_by : 'id';
		const descending =
			typeof ctx.query.sort_order === 'string' &&
			ctx.query.sort_order.toUpperCase() === 'DESC';
		const vertices = scenarioIsEmpty()
			? []
			: space.vertices.filter(
					(vertex) =>
						vertex.tag === tag && predicate(vertexSearchRecord(vertex)),
				);
		const sorted = sortItems(vertices, sortBy, descending, vertexSearchRecord);
		return envelope(paginate(sorted.map(vertexRow), offset, limit));
	}) satisfies MockEntry,

	'GET /api/v1/data/spaces/{name}/edge-types/{edge_name}/edges': ((ctx) => {
		const space = spaceOrThrow(String(ctx.path.name ?? ''));
		const edgeType = String(ctx.path.edge_name ?? '');
		const limit = readPositiveInt(ctx.query.limit, 50) || 50;
		const offset = readPositiveInt(ctx.query.offset, 0);
		const predicate = compilePredicate(
			typeof ctx.query.filter === 'string' ? ctx.query.filter : null,
		);
		const sortBy =
			typeof ctx.query.sort_by === 'string' ? ctx.query.sort_by : 'id';
		const descending =
			typeof ctx.query.sort_order === 'string' &&
			ctx.query.sort_order.toUpperCase() === 'DESC';
		const edges = scenarioIsEmpty()
			? []
			: space.edges.filter(
					(edge) => edge.type === edgeType && predicate(edgeSearchRecord(edge)),
				);
		const sorted = sortItems(edges, sortBy, descending, edgeSearchRecord);
		return envelope(paginate(sorted.map(edgeRow), offset, limit));
	}) satisfies MockEntry,

	'GET /api/v1/schema/spaces/{name}/statistics': ((ctx) => {
		const space = spaceOrThrow(String(ctx.path.name ?? ''));
		const empty = scenarioIsEmpty();
		return envelope({
			tag_count: empty ? 0 : space.tags.length,
			edge_type_count: empty ? 0 : space.edge_types.length,
			index_count: empty ? 0 : space.indexes.length,
			estimated_vertex_count: empty ? 0 : space.vertices.length,
			estimated_edge_count: empty ? 0 : space.edges.length,
		});
	}) satisfies MockEntry,
};
