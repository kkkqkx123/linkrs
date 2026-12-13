/**
 * Mock handlers for graph browsing endpoints (`/api/v1/graph/**`).
 *
 * Direction and edge-type filters are honored so neighbour expansion can be
 * debugged: an `OUT` walk must not return incoming edges.
 */

import {
	MockFailure,
	envelope,
	type MockEntry,
	type MockRegistry,
} from '../index';
import { faultFor } from '../scenario';
import { findVertex, requireSpace, type SpaceData } from '../store';
import type { MockEdge, MockVertex } from '../fixtures';

function spaceOrThrow(name: string | undefined): SpaceData {
	const fault = faultFor('data');
	if (fault) throw new MockFailure(fault.status, fault.code, fault.message);
	return requireSpace(name);
}

function vertexOrThrow(space: SpaceData, vid: string): MockVertex {
	const vertex = findVertex(space, vid);
	if (!vertex) {
		throw new MockFailure(
			404,
			'VERTEX_NOT_FOUND',
			`Vertex ${vid} does not exist`,
		);
	}
	return vertex;
}

function vertexPayload(vertex: MockVertex) {
	return {
		vid: vertex.id,
		tags: { [vertex.tag]: vertex.properties },
	};
}

function neighborPayload(edge: MockEdge, other: MockVertex, direction: string) {
	return {
		vertex: {
			vid: other.id,
			tag: { name: other.tag, properties: other.properties },
		},
		properties: other.properties,
		edge_type: edge.type,
		direction,
		rank: edge.rank,
		edge_properties: edge.properties,
	};
}

export const graphHandlers: MockRegistry = {
	'GET /api/v1/graph/vertices/{vid}': ((ctx) => {
		const space = spaceOrThrow(
			typeof ctx.query.space === 'string' ? ctx.query.space : undefined,
		);
		const vertex = vertexOrThrow(space, String(ctx.path.vid ?? ''));
		return envelope({ vertex: vertexPayload(vertex) });
	}) satisfies MockEntry,

	'GET /api/v1/graph/vertices/{vid}/neighbors': ((ctx) => {
		const space = spaceOrThrow(
			typeof ctx.query.space === 'string' ? ctx.query.space : undefined,
		);
		const vid = String(ctx.path.vid ?? '');
		vertexOrThrow(space, vid);
		const direction = String(ctx.query.direction ?? 'BOTH').toUpperCase();
		const edgeType =
			typeof ctx.query.edge_type === 'string' ? ctx.query.edge_type : null;
		const neighbors = space.edges
			.filter((edge) => {
				if (edgeType && edge.type !== edgeType) return false;
				if (direction === 'OUT') return edge.src === vid;
				if (direction === 'IN') return edge.dst === vid;
				return edge.src === vid || edge.dst === vid;
			})
			.map((edge) => {
				const outgoing = edge.src === vid;
				const otherId = outgoing ? edge.dst : edge.src;
				const other = findVertex(space, otherId);
				if (!other) return null;
				return neighborPayload(edge, other, outgoing ? 'OUT' : 'IN');
			})
			.filter(
				(entry): entry is ReturnType<typeof neighborPayload> => entry !== null,
			);
		return envelope({
			vid,
			space: space.name,
			direction,
			edge_type: edgeType,
			neighbors,
		});
	}) satisfies MockEntry,

	'GET /api/v1/graph/edges': ((ctx) => {
		const space = spaceOrThrow(
			typeof ctx.query.space === 'string' ? ctx.query.space : undefined,
		);
		const src = typeof ctx.query.src === 'string' ? ctx.query.src : null;
		const dst = typeof ctx.query.dst === 'string' ? ctx.query.dst : null;
		const edgeType =
			typeof ctx.query.edge_type === 'string' ? ctx.query.edge_type : null;
		const rank = Number(ctx.query.rank ?? 0);
		const edge = space.edges.find(
			(entry) =>
				(src === null || entry.src === src) &&
				(dst === null || entry.dst === dst) &&
				(edgeType === null || entry.type === edgeType) &&
				(!Number.isFinite(rank) || entry.rank === rank),
		);
		if (!edge) {
			throw new MockFailure(
				404,
				'EDGE_NOT_FOUND',
				`Edge ${src} -> ${dst} does not exist`,
			);
		}
		return envelope({
			edge: {
				src: edge.src,
				dst: edge.dst,
				edge_type: edge.type,
				rank: edge.rank,
				properties: edge.properties,
			},
		});
	}) satisfies MockEntry,
};
