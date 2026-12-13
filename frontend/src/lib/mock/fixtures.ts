/**
 * Seed data for the in-memory mock graph.
 *
 * The mock store copies these values at startup (see `store.ts`), so every
 * mutation performed through the mock API is discarded on reload. Vertex ids
 * are deliberately large integers kept as strings to exercise the json-bigint
 * path in the API client.
 */

export interface PropertyField {
	name: string;
	data_type: string;
	nullable: boolean;
	default_value: unknown;
}

export interface MockTag {
	id: number;
	name: string;
	fields: PropertyField[];
	comment: string;
	created_at: number;
}

export interface MockEdgeType {
	id: number;
	name: string;
	fields: PropertyField[];
	comment: string;
	created_at: number;
}

export interface MockIndex {
	id: number;
	name: string;
	index_type: string;
	fields: string[];
	status: string;
	created_at: number;
	progress: number | null;
}

export interface MockVertex {
	id: string;
	tag: string;
	properties: Record<string, unknown>;
}

export interface MockEdge {
	id: string;
	type: string;
	src: string;
	dst: string;
	rank: number;
	properties: Record<string, unknown>;
}

export interface MockUser {
	username: string;
	role: string;
	status: string;
	last_active: string;
}

export const demoSpace = 'social';

export const demoTags: MockTag[] = [
	{
		id: 1,
		name: 'person',
		fields: [
			{
				name: 'name',
				data_type: 'STRING',
				nullable: false,
				default_value: null,
			},
			{ name: 'age', data_type: 'INT64', nullable: true, default_value: null },
			{
				name: 'content',
				data_type: 'STRING',
				nullable: true,
				default_value: null,
			},
			{
				name: 'embedding',
				data_type: 'VECTOR(8)',
				nullable: true,
				default_value: null,
			},
		],
		comment: 'demo person tag',
		created_at: 1735689600,
	},
	{
		id: 2,
		name: 'company',
		fields: [
			{
				name: 'title',
				data_type: 'STRING',
				nullable: false,
				default_value: null,
			},
		],
		comment: '',
		created_at: 1735689660,
	},
];

export const demoEdgeTypes: MockEdgeType[] = [
	{
		id: 1,
		name: 'knows',
		fields: [
			{
				name: 'since',
				data_type: 'DATETIME',
				nullable: true,
				default_value: null,
			},
		],
		comment: '',
		created_at: 1735689700,
	},
	{
		id: 2,
		name: 'works_at',
		fields: [],
		comment: '',
		created_at: 1735689710,
	},
];

export const demoIndexes: MockIndex[] = [
	{
		id: 1,
		name: 'person_name_idx',
		index_type: 'TAG',
		fields: ['name'],
		status: 'finished',
		created_at: 1735689800,
		progress: 100,
	},
	{
		id: 2,
		name: 'person_age_idx',
		index_type: 'TAG',
		fields: ['age'],
		status: 'creating',
		created_at: 1735689900,
		progress: 45,
	},
];

export const demoVertices: MockVertex[] = [
	{
		id: '9007199254740993',
		tag: 'person',
		properties: {
			name: 'Alice',
			age: 30,
			content: 'Alice builds graph databases.',
		},
	},
	{
		id: '9007199254740994',
		tag: 'person',
		properties: {
			name: 'Bob',
			age: 41,
			content: 'Bob writes storage engines.',
		},
	},
	{
		id: '9007199254740995',
		tag: 'person',
		properties: {
			name: 'Carol',
			age: 25,
			content: 'Carol tests query planners.',
		},
	},
	{
		id: '9007199254740997',
		tag: 'person',
		properties: {
			name: 'Dave',
			age: 36,
			content: 'Dave designs vector indexes.',
		},
	},
	{
		id: '9007199254740996',
		tag: 'company',
		properties: { title: 'Linkrs Inc.' },
	},
];

export const demoEdges: MockEdge[] = [
	{
		id: 'e1',
		type: 'knows',
		src: '9007199254740993',
		dst: '9007199254740994',
		rank: 0,
		properties: { since: '2021-03-01T00:00:00' },
	},
	{
		id: 'e2',
		type: 'knows',
		src: '9007199254740993',
		dst: '9007199254740995',
		rank: 0,
		properties: { since: '2022-07-15T00:00:00' },
	},
	{
		id: 'e3',
		type: 'works_at',
		src: '9007199254740994',
		dst: '9007199254740996',
		rank: 0,
		properties: {},
	},
	{
		id: 'e4',
		type: 'knows',
		src: '9007199254740995',
		dst: '9007199254740997',
		rank: 0,
		properties: { since: '2023-01-10T00:00:00' },
	},
];

export const demoUsers: MockUser[] = [
	{
		username: 'root',
		role: 'GOD',
		status: 'enabled',
		last_active: '2026-10-07T00:00:00Z',
	},
	{
		username: 'demo',
		role: 'ADMIN',
		status: 'enabled',
		last_active: '2026-10-07T00:00:00Z',
	},
	{
		username: 'viewer',
		role: 'VIEWER',
		status: 'disabled',
		last_active: '2026-09-18T00:00:00Z',
	},
];

/** Vector / fulltext indexes the retrieval panels can search. */
export const demoVectorIndex = {
	name: 'space_vec_1',
	space_id: 1,
	tag_name: 'person',
	field_name: 'embedding',
	vector_size: 8,
	distance: 'Cosine',
};

export const demoFulltextIndex = {
	name: 'person_content_idx',
	space_id: 1,
	tag_name: 'person',
	field_name: 'content',
};
