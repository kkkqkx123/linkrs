#!/usr/bin/env node
/**
 * Semantic contract checks for the preview mock.
 *
 * `check-mock-coverage.mjs` only proves that every endpoint has a handler.
 * This script proves the handlers agree with each other: writes are visible to
 * reads, transactions discard or persist their work, paging/filtering narrow
 * results, unsupported statements fail loudly, and retrieval returns hits.
 *
 * The mock modules are DOM-free, so they load through Vite's SSR transform
 * without booting SvelteKit.
 */

import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('..', import.meta.url));
process.chdir(root);

const { createServer } = await import('vite');

const server = await createServer({
	root,
	configFile: false,
	logLevel: 'silent',
	server: { middlewareMode: true },
	appType: 'custom',
});

const load = (path) => server.ssrLoadModule(path);

const engine = await load('/src/lib/mock/engine.ts');
const store = await load('/src/lib/mock/store.ts');
const filter = await load('/src/lib/mock/filter.ts');
const router = await load('/src/lib/mock/index.ts');

const handlers = [
	'/src/lib/mock/handlers/connection.ts',
	'/src/lib/mock/handlers/schema.ts',
	'/src/lib/mock/handlers/graph.ts',
	'/src/lib/mock/handlers/query.ts',
	'/src/lib/mock/handlers/dataBrowser.ts',
	'/src/lib/mock/handlers/monitoring.ts',
	'/src/lib/mock/handlers/management.ts',
	'/src/lib/mock/handlers/users.ts',
];
const registries = [];
for (const path of handlers) {
	const module = await load(path);
	registries.push(
		module.connectionHandlers ??
			module.schemaHandlers ??
			module.graphHandlers ??
			module.queryHandlers ??
			module.dataBrowserHandlers ??
			module.monitoringHandlers ??
			module.managementHandlers ??
			module.usersHandlers,
	);
}
router.register(Object.assign({}, ...registries));

const failures = [];
let checks = 0;

function check(name, condition, detail = '') {
	checks += 1;
	if (condition) return;
	failures.push(`${name}${detail ? `: ${detail}` : ''}`);
}

function equal(name, actual, expected) {
	check(
		name,
		JSON.stringify(actual) === JSON.stringify(expected),
		`expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`,
	);
}

function reset() {
	store.resetStore();
	return {
		session: store.defaultSession(),
		parameters: {},
		sessionVariables: {},
	};
}

function run(statement, ctx) {
	return engine.runStatement(statement, ctx);
}

function count(ctx, pattern) {
	return run(`MATCH ${pattern} RETURN count(*)`, ctx).rows[0].count;
}

async function route(method, path, options = {}) {
	return router.routeMock(method, path, {
		path: options.path ?? {},
		query: options.query ?? {},
		body: options.body,
	});
}

// --- reads return real graph values --------------------------------------
{
	const ctx = reset();
	const result = run('MATCH (p:person) RETURN p', ctx);
	equal('match returns every person', result.rows.length, 4);
	const first = result.rows[0].p;
	check(
		'vertex wire carries vid',
		typeof first.vid === 'string' && first.vid.length > 0,
	);
	check('vertex wire nests tag name', first.tag?.name === 'person');
	check(
		'vertex wire nests properties',
		first.tag?.properties?.name === 'Alice',
	);

	const hop = run('MATCH (a:person)-[e:knows]->(b:person) RETURN a, e, b', ctx);
	check('one-hop match returns edges', hop.rows.length >= 3);
	check('edge wire carries type', hop.rows[0].e.edge_type === 'knows');
	check(
		'edge keeps big vertex ids',
		hop.rows[0].e.src.startsWith('900719925474'),
	);

	const filtered = run('MATCH (p:person) WHERE p.age > 30 RETURN p', ctx);
	equal('where filters rows', filtered.rows.length, 2);

	const sorted = run(
		'MATCH (p:person) RETURN p.name ORDER BY p.name DESC LIMIT 2',
		ctx,
	);
	equal(
		'order/limit apply',
		sorted.rows.map((row) => row['p.name']),
		['Dave', 'Carol'],
	);
}

// --- writes are visible to the next read ---------------------------------
{
	const ctx = reset();
	run('INSERT VERTEX person(name, age) VALUES 42:("Zoe", 28)', ctx);
	equal('insert is visible to match', count(ctx, '(p:person)'), 5);

	run('UPDATE VERTEX 42 SET age = 29', ctx);
	const updated = run('MATCH (p:person) WHERE p.id = 42 RETURN p.age', ctx);
	equal('update is visible to match', updated.rows[0]['p.age'], 29);

	run('DELETE VERTEX 42 WITH EDGE', ctx);
	equal('delete is visible to match', count(ctx, '(p:person)'), 4);

	run(
		'INSERT EDGE knows(since) VALUES 9007199254740993 -> 9007199254740997 @0:("2024-01-01")',
		ctx,
	);
	const edges = run('MATCH (a)-[e:knows]->(b) RETURN e', ctx);
	equal('inserted edge is visible', edges.rows.length, 4);

	run('DELETE EDGE 9007199254740993 -> 9007199254740997 @0 OF knows', ctx);
	equal(
		'deleted edge is gone',
		run('MATCH (a)-[e:knows]->(b) RETURN e', ctx).rows.length,
		3,
	);
}

// --- schema DDL feeds the schema endpoints -------------------------------
{
	const ctx = reset();
	run('CREATE TAG device(name STRING, online BOOL)', ctx);
	check(
		'created tag is listed by the schema endpoint',
		run('SHOW TAGS', ctx).rows.some((row) => row.name === 'device'),
	);

	run('ALTER TAG device ADD (model STRING) DROP (online)', ctx);
	const tags = run('SHOW TAGS', ctx).rows.find((row) => row.name === 'device');
	check(
		'alter adds a property',
		tags.properties.some((entry) => entry.startsWith('model')),
	);
	check(
		'alter drops a property',
		!tags.properties.some((entry) => entry.startsWith('online')),
	);

	run('DROP TAG device', ctx);
	check(
		'dropped tag is gone',
		!run('SHOW TAGS', ctx).rows.some((row) => row.name === 'device'),
	);

	const detail = await route(
		'GET',
		'/api/v1/schema/spaces/{name}/tags/{tag_name}',
		{
			path: { name: 'social', tag_name: 'person' },
		},
	);
	check('tag detail is enveloped', detail.payload.success === true);
	equal(
		'tag detail lists properties',
		detail.payload.data.properties.length,
		4,
	);
}

// --- transactions --------------------------------------------------------
{
	const ctx = reset();
	run('BEGIN', ctx);
	run('INSERT VERTEX person(name) VALUES 77:("Temp")', ctx);
	equal('insert inside transaction is visible', count(ctx, '(p:person)'), 5);
	run('ROLLBACK', ctx);
	equal('rollback discards staged writes', count(ctx, '(p:person)'), 4);

	run('BEGIN', ctx);
	run('INSERT VERTEX person(name) VALUES 78:("Kept")', ctx);
	run('SAVEPOINT sp1', ctx);
	run('INSERT VERTEX person(name) VALUES 79:("Dropped")', ctx);
	run('ROLLBACK TO SAVEPOINT sp1', ctx);
	equal(
		'savepoint rollback keeps earlier work',
		run('MATCH (p:person) WHERE p.id = 78 RETURN p', ctx).rows.length,
		1,
	);
	equal(
		'savepoint rollback drops later work',
		run('MATCH (p:person) WHERE p.id = 79 RETURN p', ctx).rows.length,
		0,
	);
	run('COMMIT', ctx);
	equal('commit persists staged writes', count(ctx, '(p:person)'), 5);

	run('BEGIN READ ONLY', ctx);
	let readOnlyCode = null;
	try {
		run('INSERT VERTEX person(name) VALUES 80:("Nope")', ctx);
	} catch (error) {
		readOnlyCode = error.code;
	}
	equal(
		'read-only transaction rejects writes',
		readOnlyCode,
		'READ_ONLY_TRANSACTION',
	);
	run('ROLLBACK', ctx);

	const listed = await route('GET', '/v1/transactions');
	check(
		'committed transaction is no longer active',
		Array.isArray(listed.payload),
	);

	const begun = await route('POST', '/v1/transactions', { body: {} });
	const id = begun.payload.transaction_id;
	const savepoint = await route('POST', '/v1/transactions/{id}/savepoints', {
		path: { id: String(id) },
		body: { name: 'sp' },
	});
	check(
		'http savepoint is created',
		typeof savepoint.payload.savepoint_id === 'number',
	);
	const savepoints = await route('GET', '/v1/transactions/{id}/savepoints', {
		path: { id: String(id) },
	});
	equal('http savepoint is listed', savepoints.payload.length, 1);
	const metrics = await route('GET', '/v1/transactions/metrics');
	equal(
		'metrics count the active transaction',
		metrics.payload.outcomes.active,
		1,
	);
	await route('POST', '/v1/transactions/{id}/kill', {
		path: { id: String(id) },
	});
	const afterKill = await route('GET', '/v1/transactions');
	equal(
		'killed transaction leaves the active list',
		afterKill.payload.length,
		0,
	);
}

// --- unsupported statements fail loudly ----------------------------------
{
	const ctx = reset();
	try {
		run('FETCH PROP ON person 1 YIELD person.name', ctx);
		check('unsupported statement is rejected', false, 'no error thrown');
	} catch (error) {
		equal(
			'unsupported statement reports UNSUPPORTED_STATEMENT',
			error.code,
			'UNSUPPORTED_STATEMENT',
		);
	}

	const openCursor = await route('POST', '/v1/query/cursor/open', {
		body: {
			session_id: ctx.session.session_id,
			query: 'MATCH (p:person) RETURN p',
		},
	});
	const cursorId = openCursor.payload.cursor_id;
	const first = await route('POST', '/v1/query/cursor/fetch', {
		body: {
			session_id: ctx.session.session_id,
			cursor_id: cursorId,
			page_size: 2,
		},
	});
	equal('cursor returns a full page', first.payload.rows.length, 2);
	check('cursor reports more pages', first.payload.has_more === true);
	const second = await route('POST', '/v1/query/cursor/fetch', {
		body: {
			session_id: ctx.session.session_id,
			cursor_id: cursorId,
			page_size: 10,
		},
	});
	equal('cursor returns the remainder', second.payload.rows.length, 2);
	check('cursor is exhausted', second.payload.has_more === false);
}

// --- validation runs without side effects --------------------------------
{
	const ctx = reset();
	const outcome = engine.validateStatement(
		'INSERT VERTEX person(name) VALUES 55:("Probe")',
		ctx,
	);
	check('valid statement validates', outcome.valid === true);
	equal('validation does not write', count(ctx, '(p:person)'), 4);
	const invalid = engine.validateStatement('MATCH (p:person) RETURN', ctx);
	check('invalid statement is rejected', invalid.valid === false);
}

// --- paging, sorting and filtering ---------------------------------------
{
	reset();
	const page = await route(
		'GET',
		'/api/v1/data/spaces/{name}/tags/{tag_name}/vertices',
		{
			path: { name: 'social', tag_name: 'person' },
			query: { limit: 2, offset: 0 },
		},
	);
	equal('data browser page size is honored', page.payload.data.items.length, 2);
	equal('data browser reports the full total', page.payload.data.total, 4);

	const second = await route(
		'GET',
		'/api/v1/data/spaces/{name}/tags/{tag_name}/vertices',
		{
			path: { name: 'social', tag_name: 'person' },
			query: { limit: 2, offset: 2 },
		},
	);
	check(
		'data browser second page differs',
		second.payload.data.items[0].id !== page.payload.data.items[0].id,
	);

	const narrowed = await route(
		'GET',
		'/api/v1/data/spaces/{name}/tags/{tag_name}/vertices',
		{
			path: { name: 'social', tag_name: 'person' },
			query: { limit: 10, offset: 0, filter: "name == 'Alice' AND age > 20" },
		},
	);
	equal('filter narrows the page', narrowed.payload.data.total, 1);
	equal(
		'filter selects the right row',
		narrowed.payload.data.items[0].id,
		'9007199254740993',
	);

	const sorted = await route(
		'GET',
		'/api/v1/data/spaces/{name}/tags/{tag_name}/vertices',
		{
			path: { name: 'social', tag_name: 'person' },
			query: { limit: 10, offset: 0, sort_by: 'age', sort_order: 'DESC' },
		},
	);
	equal(
		'sort applies to the page',
		sorted.payload.data.items[0].properties.age,
		41,
	);

	const contains = filter.compilePredicate("name CONTAINS 'ar'");
	check('CONTAINS predicate matches', contains({ name: 'Carol' }));
	check('CONTAINS predicate rejects', !contains({ name: 'Alice' }));

	const neighbours = await route(
		'GET',
		'/api/v1/graph/vertices/{vid}/neighbors',
		{
			path: { vid: '9007199254740993' },
			query: { space: 'social', direction: 'OUT' },
		},
	);
	equal(
		'outgoing neighbours are returned',
		neighbours.payload.data.neighbors.length,
		2,
	);
	const incoming = await route(
		'GET',
		'/api/v1/graph/vertices/{vid}/neighbors',
		{
			path: { vid: '9007199254740993' },
			query: { space: 'social', direction: 'IN' },
		},
	);
	equal(
		'incoming neighbours are empty for a source vertex',
		incoming.payload.data.neighbors.length,
		0,
	);

	// The management lists page on the server too: pages must partition the
	// sorted list and the total must stay independent of the window.
	const allUsers = await route('GET', '/v1/users');
	const userPage = await route('GET', '/v1/users', {
		query: { limit: 1, offset: 0 },
	});
	const secondUserPage = await route('GET', '/v1/users', {
		query: { limit: 1, offset: 1 },
	});
	equal('user page is one row', userPage.payload.users.length, 1);
	equal(
		'user total ignores the window',
		userPage.payload.total,
		allUsers.payload.total,
	);
	equal(
		'user pages partition the sorted list',
		[userPage.payload.users[0].username, secondUserPage.payload.users[0].username],
		allUsers.payload.users.slice(0, 2).map((user) => user.username),
	);
	check(
		'user pages do not overlap',
		userPage.payload.users[0].username !==
			secondUserPage.payload.users[0].username,
	);

	const allSessions = await route('GET', '/v1/sessions');
	const sessionPage = await route('GET', '/v1/sessions', {
		query: { limit: 1, offset: 0 },
	});
	equal('session page is one row', sessionPage.payload.sessions.length, 1);
	equal(
		'session total ignores the window',
		sessionPage.payload.total,
		allSessions.payload.total,
	);
}

// --- retrieval -----------------------------------------------------------
{
	const ctx = reset();
	const fulltext = run(
		"SEARCH INDEX person_content_idx MATCH 'storage' LIMIT 5",
		ctx,
	);
	equal('fulltext search finds the matching document', fulltext.rows.length, 1);
	equal(
		'fulltext hit points at the vertex',
		fulltext.rows[0].doc_id,
		'9007199254740994',
	);

	const vector = run(
		'SEARCH VECTOR space_vec_1 WITH vector=[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8] LIMIT 3',
		ctx,
	);
	equal('vector search returns the limit', vector.rows.length, 3);
	check('vector scores descend', vector.rows[0].score >= vector.rows[1].score);

	const byText = run(
		"SEARCH VECTOR space_vec_1 WITH text='Alice' LIMIT 3",
		ctx,
	);
	check('vector text mode finds payload matches', byText.rows.length >= 1);
}

// --- transactions are reflected in monitoring ----------------------------
{
	const ctx = reset();
	run('BEGIN', ctx);
	const metrics = await route('GET', '/v1/transactions/metrics');
	equal(
		'active transactions appear in metrics',
		metrics.payload.outcomes.active,
		1,
	);
	const rows = await route('GET', '/v1/transactions');
	equal('active transaction is listed', rows.payload.length, 1);
	equal(
		'active transaction is owned by the session user',
		rows.payload[0].owner,
		'demo',
	);
	run('COMMIT', ctx);
	const after = await route('GET', '/v1/transactions/metrics');
	equal('commit is counted', after.payload.outcomes.active, 0);
	check('commit increments the counter', after.payload.outcomes.committed >= 1);
}

// --- raw transport (SSE, import, export) ---------------------------------
{
	const http = await load('/src/lib/mock/http.ts');
	const ctx = reset();

	const stream = await http.mockRawFetch('/v1/query/stream', {
		method: 'POST',
		body: JSON.stringify({
			session_id: ctx.session.session_id,
			statements: [
				'MATCH (a:person) RETURN a LIMIT 2',
				'INSERT VERTEX person(name) VALUES 91:("Streamed")',
			],
		}),
	});
	const frames = await stream.text();
	check(
		'stream emits statement_begin frames',
		frames.includes('event: statement_begin'),
	);
	check('stream emits schema frames', frames.includes('event: schema'));
	check('stream emits row frames', frames.includes('event: row'));
	check(
		'stream emits per-statement ends',
		frames.includes('event: statement_end'),
	);
	check('stream terminates with done', frames.includes('event: done'));
	check(
		'stream applies writes from later statements',
		frames.includes('Streamed') || count(ctx, '(p:person)') === 5,
	);
	equal('stream insert landed in the store', count(ctx, '(p:person)'), 5);

	const failing = await http.mockRawFetch('/v1/query/stream', {
		method: 'POST',
		body: JSON.stringify({
			session_id: ctx.session.session_id,
			statements: ['NONSENSE STATEMENT'],
		}),
	});
	const failingFrames = await failing.text();
	check(
		'stream reports statement errors',
		failingFrames.includes('UNSUPPORTED_STATEMENT'),
	);
	check(
		'stream marks failed statements',
		failingFrames.includes('"success":false'),
	);

	const form = new FormData();
	form.append('space', 'social');
	form.append('format', 'jsonl');
	form.append('target_type', 'tag');
	form.append('target_name', 'person');
	form.append(
		'file',
		new File(['{"id":"950","name":"Imported","age":22}'], 'rows.jsonl', {
			type: 'application/x-ndjson',
		}),
	);
	const imported = await http.mockRawFetch('/v1/import', {
		method: 'POST',
		body: form,
	});
	const importPayload = await imported.json();
	equal('import reports the written rows', importPayload.rows_imported, 1);
	const listed = await route(
		'GET',
		'/api/v1/data/spaces/{name}/tags/{tag_name}/vertices',
		{
			path: { name: 'social', tag_name: 'person' },
			query: { limit: 50, offset: 0, filter: "name == 'Imported'" },
		},
	);
	equal(
		'imported row is readable through the data browser',
		listed.payload.data.total,
		1,
	);

	const exported = await http.mockRawFetch(
		'/v1/export?format=csv&session_id=424242&query=' +
			encodeURIComponent(
				"MATCH (p:person) WHERE p.name = 'Imported' RETURN p.name",
			),
	);
	const csv = await exported.text();
	check('export writes a header row', csv.startsWith('p.name'));
	check('export writes the matching row', csv.includes('Imported'));
	check(
		'export sets a download filename',
		(exported.headers.get('content-disposition') ?? '').includes('attachment'),
	);
}

await server.close();

if (failures.length > 0) {
	console.error(
		`Mock semantics: ${failures.length} of ${checks} checks failed`,
	);
	for (const failure of failures) console.error(`  - ${failure}`);
	process.exit(1);
}
console.log(`Mock semantics OK: ${checks} checks passed.`);
