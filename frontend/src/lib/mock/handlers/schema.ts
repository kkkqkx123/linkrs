/**
 * Mock handlers for schema endpoints (`/v1/schema/**`, `/api/v1/schema/**`).
 *
 * Tag, edge-type, space and index DDL mutates the store, so a schema edit is
 * visible to the data browser, the graph endpoints and the statement engine.
 * `/api/v1/**` entries return the standard envelope because their callers use
 * `unwrap()`.
 */

import {
	MockFailure,
	envelope,
	type MockEntry,
	type MockRegistry,
} from '../index';
import { faultFor } from '../scenario';
import {
	getStore,
	isoNow,
	nowSeconds,
	requireSpace,
	spaceById,
	type SpaceData,
} from '../store';
import type {
	MockEdgeType,
	MockIndex,
	MockTag,
	PropertyField,
} from '../fixtures';

interface PropertyInput {
	name?: unknown;
	data_type?: unknown;
	nullable?: unknown;
	default_value?: unknown;
}

function toFields(properties: unknown): PropertyField[] {
	if (!Array.isArray(properties)) return [];
	return properties
		.filter(
			(entry): entry is PropertyInput =>
				typeof entry === 'object' && entry !== null,
		)
		.filter((entry) => typeof entry.name === 'string' && entry.name !== '')
		.map((entry) => ({
			name: String(entry.name),
			data_type: String(entry.data_type ?? 'STRING').toUpperCase(),
			nullable: entry.nullable !== false,
			default_value: entry.default_value ?? null,
		}));
}

function requireSpaceOrThrow(name: string | undefined): SpaceData {
	const fault = faultFor('schema');
	if (fault) throw new MockFailure(fault.status, fault.code, fault.message);
	return requireSpace(name);
}

function dropTag(space: SpaceData, name: string): void {
	space.tags = space.tags.filter((tag) => tag.name !== name);
	space.vertices = space.vertices.filter((vertex) => vertex.tag !== name);
}

function dropEdgeType(space: SpaceData, name: string): void {
	space.edge_types = space.edge_types.filter((type) => type.name !== name);
	space.edges = space.edges.filter((edge) => edge.type !== name);
}

function tagDetail(space: SpaceData, tag: MockTag) {
	return {
		id: tag.id,
		name: tag.name,
		properties: tag.fields,
		indexes: space.indexes.filter((index) =>
			index.index_type === 'TAG'
				? index.fields.some((field) =>
						tag.fields.some((entry) => entry.name === field),
					)
				: false,
		),
		created_at: tag.created_at,
	};
}

function edgeTypeDetail(space: SpaceData, edgeType: MockEdgeType) {
	return {
		id: edgeType.id,
		name: edgeType.name,
		properties: edgeType.fields,
		indexes: space.indexes.filter((index) => index.index_type === 'EDGE'),
		created_at: edgeType.created_at,
	};
}

function indexBySpace(space: SpaceData, name: string): MockIndex {
	const index = space.indexes.find((entry) => entry.name === name);
	if (!index) {
		throw new MockFailure(
			404,
			'INDEX_NOT_FOUND',
			`Index ${name} does not exist`,
		);
	}
	return index;
}

export const schemaHandlers: MockRegistry = {
	'GET /v1/schema/spaces': (() => ({
		spaces: getStore().spaces.map((space, position) => ({
			id: position + 1,
			name: space.name,
			vid_type: space.vid_type,
		})),
	})) satisfies MockEntry,

	'POST /v1/schema/spaces': ((ctx) => {
		const body = (ctx.body ?? {}) as { name?: unknown; vid_type?: unknown };
		const name = String(body.name ?? '');
		if (!name)
			throw new MockFailure(400, 'INVALID_REQUEST', 'Space name is required');
		let space = getStore().spaces.find((entry) => entry.name === name);
		if (!space) {
			space = {
				name,
				vid_type: String(body.vid_type ?? 'INT64'),
				tags: [],
				edge_types: [],
				indexes: [],
				vertices: [],
				edges: [],
				next_tag_id: 1,
				next_edge_type_id: 1,
				next_index_id: 1,
			};
			getStore().spaces.push(space);
		}
		return { message: 'space created', space_name: space.name };
	}) satisfies MockEntry,

	'GET /v1/schema/spaces/{name}': ((ctx) => {
		const space = requireSpace(String(ctx.path.name ?? ''));
		return {
			space: {
				id: getStore().spaces.indexOf(space) + 1,
				name: space.name,
				vid_type: space.vid_type,
			},
		};
	}) satisfies MockEntry,

	'DELETE /v1/schema/spaces/{name}': ((ctx) => {
		const name = String(ctx.path.name ?? '');
		const store = getStore();
		store.spaces = store.spaces.filter((space) => space.name !== name);
		store.sessions = store.sessions.filter(
			(session) => session.space_name !== name,
		);
		return { message: 'space dropped', space_name: name };
	}) satisfies MockEntry,

	'GET /v1/schema/spaces/{name}/tags': ((ctx) => {
		const space = requireSpaceOrThrow(String(ctx.path.name ?? ''));
		return {
			space_name: space.name,
			tags: space.tags.map((tag) => ({ name: tag.name, fields: tag.fields })),
		};
	}) satisfies MockEntry,

	'POST /v1/schema/spaces/{name}/tags': ((ctx) => {
		const space = requireSpaceOrThrow(String(ctx.path.name ?? ''));
		const body = (ctx.body ?? {}) as { name?: unknown; properties?: unknown };
		const name = String(body.name ?? '');
		if (!name)
			throw new MockFailure(400, 'INVALID_REQUEST', 'Tag name is required');
		if (space.tags.some((tag) => tag.name === name)) {
			throw new MockFailure(409, 'TAG_EXISTS', `Tag ${name} already exists`);
		}
		space.tags.push({
			id: space.next_tag_id,
			name,
			fields: toFields(body.properties),
			comment: '',
			created_at: nowSeconds(),
		});
		space.next_tag_id += 1;
		return { message: 'tag created', tag_name: name };
	}) satisfies MockEntry,

	'GET /api/v1/schema/spaces/{name}/tags/{tag_name}': ((ctx) => {
		const space = requireSpaceOrThrow(String(ctx.path.name ?? ''));
		const tagName = String(ctx.path.tag_name ?? '');
		const tag = space.tags.find((entry) => entry.name === tagName);
		if (!tag) {
			throw new MockFailure(
				404,
				'TAG_NOT_FOUND',
				`Tag ${tagName} does not exist`,
			);
		}
		return envelope(tagDetail(space, tag));
	}) satisfies MockEntry,

	'DELETE /api/v1/schema/spaces/{name}/tags/{tag_name}': ((ctx) => {
		const space = requireSpaceOrThrow(String(ctx.path.name ?? ''));
		const tagName = String(ctx.path.tag_name ?? '');
		if (!space.tags.some((tag) => tag.name === tagName)) {
			throw new MockFailure(
				404,
				'TAG_NOT_FOUND',
				`Tag ${tagName} does not exist`,
			);
		}
		dropTag(space, tagName);
		return { message: 'tag dropped', tag_name: tagName };
	}) satisfies MockEntry,

	'GET /v1/schema/spaces/{name}/edge-types': ((ctx) => {
		const space = requireSpaceOrThrow(String(ctx.path.name ?? ''));
		return {
			space_name: space.name,
			edge_types: space.edge_types.map((type) => ({
				name: type.name,
				fields: type.fields,
			})),
		};
	}) satisfies MockEntry,

	'POST /v1/schema/spaces/{name}/edge-types': ((ctx) => {
		const space = requireSpaceOrThrow(String(ctx.path.name ?? ''));
		const body = (ctx.body ?? {}) as { name?: unknown; properties?: unknown };
		const name = String(body.name ?? '');
		if (!name) {
			throw new MockFailure(
				400,
				'INVALID_REQUEST',
				'Edge type name is required',
			);
		}
		if (space.edge_types.some((type) => type.name === name)) {
			throw new MockFailure(
				409,
				'EDGE_TYPE_EXISTS',
				`Edge type ${name} already exists`,
			);
		}
		space.edge_types.push({
			id: space.next_edge_type_id,
			name,
			fields: toFields(body.properties),
			comment: '',
			created_at: nowSeconds(),
		});
		space.next_edge_type_id += 1;
		return { message: 'edge type created', edge_type_name: name };
	}) satisfies MockEntry,

	'GET /api/v1/schema/spaces/{name}/edge-types/{edge_name}': ((ctx) => {
		const space = requireSpaceOrThrow(String(ctx.path.name ?? ''));
		const edgeName = String(ctx.path.edge_name ?? '');
		const edgeType = space.edge_types.find((entry) => entry.name === edgeName);
		if (!edgeType) {
			throw new MockFailure(
				404,
				'EDGE_TYPE_NOT_FOUND',
				`Edge type ${edgeName} does not exist`,
			);
		}
		return envelope(edgeTypeDetail(space, edgeType));
	}) satisfies MockEntry,

	'DELETE /api/v1/schema/spaces/{name}/edge-types/{edge_name}': ((ctx) => {
		const space = requireSpaceOrThrow(String(ctx.path.name ?? ''));
		const edgeName = String(ctx.path.edge_name ?? '');
		if (!space.edge_types.some((type) => type.name === edgeName)) {
			throw new MockFailure(
				404,
				'EDGE_TYPE_NOT_FOUND',
				`Edge type ${edgeName} does not exist`,
			);
		}
		dropEdgeType(space, edgeName);
		return { message: 'edge type dropped', edge_type_name: edgeName };
	}) satisfies MockEntry,

	'GET /api/v1/schema/spaces/{name}/indexes': ((ctx) => {
		const space = requireSpaceOrThrow(String(ctx.path.name ?? ''));
		return envelope(space.indexes.map((index) => ({ ...index })));
	}) satisfies MockEntry,

	'POST /api/v1/schema/spaces/{name}/indexes': ((ctx) => {
		const space = requireSpaceOrThrow(String(ctx.path.name ?? ''));
		const body = (ctx.body ?? {}) as {
			name?: unknown;
			index_type?: unknown;
			entity_type?: unknown;
			fields?: unknown;
		};
		const name = String(body.name ?? '');
		if (!name)
			throw new MockFailure(400, 'INVALID_REQUEST', 'Index name is required');
		if (space.indexes.some((index) => index.name === name)) {
			throw new MockFailure(
				409,
				'INDEX_EXISTS',
				`Index ${name} already exists`,
			);
		}
		space.indexes.push({
			id: space.next_index_id,
			name,
			index_type: String(body.index_type ?? 'TAG'),
			fields: Array.isArray(body.fields) ? body.fields.map(String) : [],
			status: 'finished',
			created_at: nowSeconds(),
			progress: 100,
		});
		space.next_index_id += 1;
		return { message: 'index created', index_name: name };
	}) satisfies MockEntry,

	'GET /api/v1/schema/spaces/{name}/indexes/{index_name}': ((ctx) => {
		const space = requireSpaceOrThrow(String(ctx.path.name ?? ''));
		return envelope({
			...indexBySpace(space, String(ctx.path.index_name ?? '')),
		});
	}) satisfies MockEntry,

	'DELETE /api/v1/schema/spaces/{name}/indexes/{index_name}': ((ctx) => {
		const space = requireSpaceOrThrow(String(ctx.path.name ?? ''));
		const index = indexBySpace(space, String(ctx.path.index_name ?? ''));
		space.indexes = space.indexes.filter((entry) => entry.id !== index.id);
		return { message: 'index dropped', index_name: index.name };
	}) satisfies MockEntry,

	'POST /api/v1/schema/spaces/{name}/indexes/{index_name}/rebuild': ((ctx) => {
		const space = requireSpaceOrThrow(String(ctx.path.name ?? ''));
		const index = indexBySpace(space, String(ctx.path.index_name ?? ''));
		index.status = 'finished';
		index.progress = 100;
		return {
			message: 'rebuild finished',
			index_name: index.name,
			created_at: isoNow(),
		};
	}) satisfies MockEntry,
};

/** Space by numeric id, used by the retrieval index endpoints. */
export function spaceByNumericId(id: number): SpaceData {
	const space = spaceById(id);
	if (!space) {
		throw new MockFailure(404, 'SPACE_NOT_FOUND', `Space ${id} does not exist`);
	}
	return space;
}
