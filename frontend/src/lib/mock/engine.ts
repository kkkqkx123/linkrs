/**
 * Statement engine for the mock backend.
 *
 * The mock used to answer every unrecognised statement with an empty success,
 * which is the worst possible behaviour for debugging: the console reported
 * success, the data browser reported an edit, and nothing changed. This engine
 * executes the statement subset the studio actually emits — schema DDL, vertex
 * and edge DML, transaction control, MATCH queries and retrieval searches —
 * against the in-memory store, and fails loudly for anything else.
 */

import {
	beginTransaction,
	commitTransaction,
	createSavepoint,
	datasetForSession,
	findFulltextIndex,
	findSpace,
	findTransaction,
	findVectorIndex,
	reindexVector,
	requireEdgeType,
	requireSpace,
	requireTag,
	restoreStore,
	rollbackToSavepoint,
	rollbackTransaction,
	searchFulltext,
	searchVector,
	snapshotStore,
	touchTransaction,
	type MockSession,
	type MockTransaction,
	type SpaceData,
} from './store';
import type { MockEdge, MockEdgeType, MockTag, MockVertex } from './fixtures';
import { getStore } from './store';

export interface ExecContext {
	session: MockSession;
	parameters: Record<string, unknown>;
	sessionVariables: Record<string, unknown>;
}

export interface StatementResult {
	columns: string[];
	rows: Record<string, unknown>[];
	row_count: number;
	plan_node_count: number;
}

export class StatementError extends Error {
	code: string;
	position: { line: number; column: number } | null;

	constructor(
		code: string,
		message: string,
		position: { line: number; column: number } | null = null,
	) {
		super(message);
		this.name = 'StatementError';
		this.code = code;
		this.position = position;
	}
}

// --- lexer ----------------------------------------------------------------

type TokenKind = 'word' | 'number' | 'string' | 'punct' | 'op';

interface Token {
	kind: TokenKind;
	text: string;
	value?: unknown;
	start: number;
}

const PUNCTUATION = new Set([
	'(',
	')',
	'[',
	']',
	'{',
	'}',
	',',
	':',
	'.',
	';',
	'@',
	'$',
]);
const OPERATORS = [
	'->',
	'<-',
	'==',
	'!=',
	'>=',
	'<=',
	'=',
	'>',
	'<',
	'+',
	'-',
	'*',
	'/',
];

function lex(input: string): Token[] {
	const tokens: Token[] = [];
	let index = 0;
	while (index < input.length) {
		const char = input[index];
		if (/\s/.test(char)) {
			index += 1;
			continue;
		}
		if (char === '/' && input[index + 1] === '/') {
			while (index < input.length && input[index] !== '\n') index += 1;
			continue;
		}
		if (char === '-' && input[index + 1] === '-') {
			while (index < input.length && input[index] !== '\n') index += 1;
			continue;
		}
		if (char === '/' && input[index + 1] === '*') {
			index += 2;
			while (
				index < input.length &&
				!(input[index] === '*' && input[index + 1] === '/')
			) {
				index += 1;
			}
			index += 2;
			continue;
		}
		if (char === "'" || char === '"') {
			const start = index;
			index += 1;
			let text = '';
			while (index < input.length) {
				const current = input[index];
				if (current === '\\' && index + 1 < input.length) {
					text += input[index + 1];
					index += 2;
					continue;
				}
				if (current === char) {
					if (input[index + 1] === char) {
						text += char;
						index += 2;
						continue;
					}
					index += 1;
					break;
				}
				text += current;
				index += 1;
			}
			tokens.push({
				kind: 'string',
				text: input.slice(start, index),
				value: text,
				start,
			});
			continue;
		}
		if (/[0-9]/.test(char)) {
			const start = index;
			while (index < input.length && /[0-9]/.test(input[index])) index += 1;
			if (input[index] === '.' && /[0-9]/.test(input[index + 1] ?? '')) {
				index += 1;
				while (index < input.length && /[0-9]/.test(input[index])) index += 1;
			}
			if (input[index] === 'e' || input[index] === 'E') {
				let probe = index + 1;
				if (input[probe] === '+' || input[probe] === '-') probe += 1;
				if (/[0-9]/.test(input[probe] ?? '')) {
					index = probe;
					while (index < input.length && /[0-9]/.test(input[index])) index += 1;
				}
			}
			const text = input.slice(start, index);
			tokens.push({ kind: 'number', text, value: Number(text), start });
			continue;
		}
		if (/[A-Za-z_]/.test(char)) {
			const start = index;
			while (index < input.length && /[A-Za-z0-9_]/.test(input[index]))
				index += 1;
			tokens.push({ kind: 'word', text: input.slice(start, index), start });
			continue;
		}
		if (PUNCTUATION.has(char)) {
			tokens.push({ kind: 'punct', text: char, start: index });
			index += 1;
			continue;
		}
		const operator = OPERATORS.find((candidate) =>
			input.startsWith(candidate, index),
		);
		if (operator) {
			tokens.push({ kind: 'op', text: operator, start: index });
			index += operator.length;
			continue;
		}
		tokens.push({ kind: 'punct', text: char, start: index });
		index += 1;
	}
	return tokens;
}

// --- parser ---------------------------------------------------------------

class Parser {
	index = 0;

	constructor(
		private readonly tokens: Token[],
		private readonly source: string,
	) {}

	atEnd(): boolean {
		return this.index >= this.tokens.length;
	}

	peek(offset = 0): Token | undefined {
		return this.tokens[this.index + offset];
	}

	next(): Token {
		const token = this.tokens[this.index];
		if (!token) this.fail('Unexpected end of statement');
		this.index += 1;
		return token;
	}

	isWord(...words: string[]): boolean {
		const token = this.peek();
		return (
			token?.kind === 'word' &&
			words.some((word) => word.toUpperCase() === token.text.toUpperCase())
		);
	}

	acceptWord(...words: string[]): boolean {
		if (!this.isWord(...words)) return false;
		this.index += 1;
		return true;
	}

	expectWord(...words: string[]): void {
		if (!this.acceptWord(...words)) {
			this.fail(`Expected ${words.join(' or ')}`);
		}
	}

	acceptPunct(char: string): boolean {
		const token = this.peek();
		if (token?.kind !== 'punct' || token.text !== char) return false;
		this.index += 1;
		return true;
	}

	expectPunct(char: string): void {
		if (!this.acceptPunct(char)) this.fail(`Expected "${char}"`);
	}

	acceptOp(text: string): boolean {
		const token = this.peek();
		if (token?.kind !== 'op' || token.text !== text) return false;
		this.index += 1;
		return true;
	}

	expectOp(text: string): void {
		if (!this.acceptOp(text)) this.fail(`Expected "${text}"`);
	}

	identifier(): string {
		const token = this.peek();
		if (token?.kind === 'word') {
			this.index += 1;
			return token.text;
		}
		if (token?.kind === 'string' && typeof token.value === 'string') {
			this.index += 1;
			return token.value;
		}
		this.fail('Expected an identifier');
	}

	fail(message: string): never {
		const token = this.peek() ?? this.tokens[this.tokens.length - 1];
		throw new StatementError(
			'SYNTAX_ERROR',
			message,
			token ? positionOf(this.source, token.start) : null,
		);
	}
}

function positionOf(
	source: string,
	offset: number,
): { line: number; column: number } {
	let line = 1;
	let column = 1;
	for (let index = 0; index < offset && index < source.length; index += 1) {
		if (source[index] === '\n') {
			line += 1;
			column = 1;
		} else {
			column += 1;
		}
	}
	return { line, column };
}

// --- values ---------------------------------------------------------------

function resolveReference(parser: Parser, ctx: ExecContext): unknown {
	const token = parser.peek();
	if (token?.kind === 'punct' && (token.text === '$' || token.text === '@')) {
		parser.next();
		const name = parser.identifier();
		return token.text === '$'
			? (ctx.sessionVariables[name] ?? null)
			: (ctx.parameters[name] ?? null);
	}
	return parseLiteral(parser);
}

function parseLiteral(parser: Parser): unknown {
	const token = parser.next();
	if (token.kind === 'string') return token.value;
	if (token.kind === 'number') return token.value;
	if (token.kind === 'op' && token.text === '-') {
		const value = parser.next();
		if (value.kind !== 'number') parser.fail('Expected a number after "-"');
		return -(value.value as number);
	}
	if (token.kind === 'word') {
		const lowered = token.text.toLowerCase();
		if (lowered === 'true') return true;
		if (lowered === 'false') return false;
		if (lowered === 'null') return null;
		return token.text;
	}
	parser.fail('Expected a value');
}

function coerceForField(
	value: unknown,
	field?: { data_type: string },
): unknown {
	if (!field) return value;
	const type = field.data_type.toUpperCase();
	if (type.startsWith('INT')) {
		const numeric = Number(value);
		if (!Number.isFinite(numeric)) {
			throw new StatementError(
				'TYPE_MISMATCH',
				`Cannot store ${JSON.stringify(value)} in an ${field.data_type} property`,
			);
		}
		return Math.trunc(numeric);
	}
	if (
		type.startsWith('FLOAT') ||
		type.startsWith('DOUBLE') ||
		type.startsWith('VECTOR')
	) {
		const numeric = Number(value);
		if (!Number.isFinite(numeric)) {
			throw new StatementError(
				'TYPE_MISMATCH',
				`Cannot store ${JSON.stringify(value)} in a ${field.data_type} property`,
			);
		}
		return numeric;
	}
	if (type.startsWith('BOOL')) return Boolean(value);
	return typeof value === 'string' ? value : String(value);
}

// --- state helpers --------------------------------------------------------

function dataset(ctx: ExecContext): SpaceData {
	return datasetForSession(ctx.session);
}

function requireWritable(ctx: ExecContext): SpaceData {
	if (ctx.session.transaction_id !== null) {
		const txn = findTransaction(ctx.session.transaction_id);
		if (txn && txn.state === 'active') {
			if (txn.read_only) {
				throw new StatementError(
					'READ_ONLY_TRANSACTION',
					`Transaction ${txn.transaction_id} is read-only`,
				);
			}
			touchTransaction(txn);
			return txn.data;
		}
	}
	return requireSpace(ctx.session.space_name);
}

function activeTransaction(ctx: ExecContext): MockTransaction | null {
	if (ctx.session.transaction_id === null) return null;
	const txn = findTransaction(ctx.session.transaction_id);
	return txn && txn.state === 'active' ? txn : null;
}

/** Keep vector points aligned with the dataset after any vertex write. */
function refreshVectorIndexes(space: SpaceData): void {
	for (const index of getStore().vector_indexes) {
		if (index.space_id !== getStore().spaces.indexOf(space) + 1) continue;
		reindexVector(index, space);
	}
}

function emptyResult(): StatementResult {
	return { columns: [], rows: [], row_count: 0, plan_node_count: 1 };
}

function queryResult(
	columns: string[],
	rows: Record<string, unknown>[],
	planNodeCount = 2,
): StatementResult {
	return {
		columns,
		rows,
		row_count: rows.length,
		plan_node_count: planNodeCount,
	};
}

export function vertexWire(vertex: MockVertex): Record<string, unknown> {
	return {
		vid: vertex.id,
		tag: { name: vertex.tag, properties: vertex.properties },
		properties: vertex.properties,
	};
}

export function edgeWire(edge: MockEdge): Record<string, unknown> {
	return {
		src: edge.src,
		dst: edge.dst,
		edge_type: edge.type,
		rank: edge.rank,
		properties: edge.properties,
	};
}

// --- entry point ----------------------------------------------------------

export function runStatement(
	statement: string,
	ctx: ExecContext,
): StatementResult {
	const parser = new Parser(lex(statement), statement);
	if (parser.atEnd()) {
		throw new StatementError('EMPTY_STATEMENT', 'Statement is empty');
	}
	const result = dispatch(parser, ctx);
	if (!parser.atEnd()) {
		parser.fail('Unexpected trailing input');
	}
	return result;
}

function dispatch(parser: Parser, ctx: ExecContext): StatementResult {
	if (parser.acceptWord('USE')) {
		const name = parser.identifier();
		const space = findSpace(name);
		if (!space) {
			throw new StatementError(
				'SPACE_NOT_FOUND',
				`Space ${name} does not exist`,
			);
		}
		ctx.session.space_name = space.name;
		return queryResult(
			['id', 'name', 'vid_type'],
			[
				{
					id: getStore().spaces.indexOf(space) + 1,
					name: space.name,
					vid_type: space.vid_type,
				},
			],
		);
	}
	if (parser.acceptWord('BEGIN', 'START')) {
		parser.acceptWord('TRANSACTION', 'WORK');
		const readOnly = parser.acceptWord('READ');
		if (readOnly) parser.expectWord('ONLY');
		if (activeTransaction(ctx)) {
			throw new StatementError(
				'TRANSACTION_ALREADY_ACTIVE',
				'Session already has an active transaction',
			);
		}
		const txn = beginTransaction(ctx.session, { read_only: readOnly });
		return queryResult(
			['transaction_id', 'status'],
			[{ transaction_id: txn.transaction_id, status: 'Active' }],
		);
	}
	if (parser.acceptWord('COMMIT')) {
		parser.acceptWord('TRANSACTION', 'WORK');
		const txn = activeTransaction(ctx);
		if (!txn) {
			throw new StatementError(
				'NO_ACTIVE_TRANSACTION',
				'No active transaction to commit',
			);
		}
		commitTransaction(txn.transaction_id);
		return queryResult(
			['transaction_id', 'message'],
			[{ transaction_id: txn.transaction_id, message: 'committed' }],
		);
	}
	if (parser.acceptWord('ROLLBACK')) {
		parser.acceptWord('TRANSACTION', 'WORK');
		const txn = activeTransaction(ctx);
		if (!txn) {
			throw new StatementError(
				'NO_ACTIVE_TRANSACTION',
				'No active transaction to rollback',
			);
		}
		if (parser.acceptWord('TO')) {
			parser.expectWord('SAVEPOINT');
			const name = parser.identifier();
			const savepoint = txn.savepoints.find((entry) => entry.name === name);
			if (!savepoint) {
				throw new StatementError(
					'SAVEPOINT_NOT_FOUND',
					`Savepoint '${name}' does not exist`,
				);
			}
			rollbackToSavepoint(txn, savepoint.id);
			return queryResult(
				['transaction_id', 'message'],
				[
					{
						transaction_id: txn.transaction_id,
						message: `rolled back to ${name}`,
					},
				],
			);
		}
		rollbackTransaction(txn.transaction_id);
		return queryResult(
			['transaction_id', 'message'],
			[{ transaction_id: txn.transaction_id, message: 'rolled back' }],
		);
	}
	if (parser.acceptWord('SAVEPOINT')) {
		const txn = activeTransaction(ctx);
		if (!txn) {
			throw new StatementError(
				'NO_ACTIVE_TRANSACTION',
				'No active transaction, cannot create savepoint',
			);
		}
		const savepoint = createSavepoint(txn, parser.identifier());
		return queryResult(
			['savepoint_id', 'name'],
			[{ savepoint_id: savepoint.id, name: savepoint.name }],
		);
	}
	if (parser.acceptWord('CREATE')) return execCreate(parser, ctx);
	if (parser.acceptWord('DROP')) return execDrop(parser, ctx);
	if (parser.acceptWord('ALTER')) return execAlter(parser, ctx);
	if (parser.acceptWord('INSERT')) return execInsert(parser, ctx);
	if (parser.acceptWord('UPDATE')) return execUpdate(parser, ctx);
	if (parser.acceptWord('DELETE')) return execDelete(parser, ctx);
	if (parser.acceptWord('MATCH')) return execMatch(parser, ctx);
	if (parser.acceptWord('SHOW')) return execShow(parser, ctx);
	if (parser.acceptWord('SEARCH')) return execSearch(parser, ctx);
	if (parser.acceptWord('EXPLAIN')) {
		const inner = statementRest(parser);
		const plan = planFor(inner);
		return queryResult(['plan'], [{ plan: plan.text }], plan.nodes);
	}
	throw new StatementError(
		'UNSUPPORTED_STATEMENT',
		`The preview mock does not implement this statement: ${statementHead(parser)}`,
	);
}

function statementHead(parser: Parser): string {
	const token = parser.peek();
	return token ? token.text.toUpperCase() : '<end>';
}

/** Reassemble the remaining source text (used by EXPLAIN). */
function statementRest(parser: Parser): string {
	const token = parser.peek();
	if (!token) return '';
	return parserTokensFrom(parser).join(' ');
}

function parserTokensFrom(parser: Parser): string[] {
	const words: string[] = [];
	while (!parser.atEnd()) {
		words.push(parser.next().text);
	}
	return words;
}

// --- schema ---------------------------------------------------------------

function parseFieldList(parser: Parser): MockTag['fields'] {
	const fields: MockTag['fields'] = [];
	if (!parser.acceptPunct('(')) return fields;
	if (parser.acceptPunct(')')) return fields;
	for (;;) {
		const name = parser.identifier();
		const dataType = parser.identifier();
		let nullable = true;
		let defaultValue: unknown = null;
		if (parser.acceptWord('NOT')) {
			parser.expectWord('NULL');
			nullable = false;
		} else {
			parser.acceptWord('NULL');
		}
		if (parser.acceptWord('DEFAULT')) defaultValue = parseLiteral(parser);
		fields.push({
			name,
			data_type: dataType.toUpperCase(),
			nullable,
			default_value: defaultValue,
		});
		if (parser.acceptPunct(',')) continue;
		parser.expectPunct(')');
		return fields;
	}
}

function execCreate(parser: Parser, ctx: ExecContext): StatementResult {
	if (parser.acceptWord('SPACE')) {
		parser.acceptWord('IF');
		if (parser.isWord('NOT')) {
			parser.next();
			parser.expectWord('EXISTS');
		}
		const name = parser.identifier();
		if (findSpace(name)) {
			return queryResult(
				['message', 'space_name'],
				[{ message: 'space already exists', space_name: name }],
			);
		}
		const vidType = parser.acceptPunct('(')
			? readSpaceOptions(parser)
			: 'INT64';
		getStore().spaces.push({
			name,
			vid_type: vidType,
			tags: [],
			edge_types: [],
			indexes: [],
			vertices: [],
			edges: [],
			next_tag_id: 1,
			next_edge_type_id: 1,
			next_index_id: 1,
		});
		return queryResult(
			['message', 'space_name'],
			[{ message: 'space created', space_name: name }],
		);
	}
	if (parser.acceptWord('TAG')) {
		const space = requireWritable(ctx);
		const name = parser.identifier();
		if (space.tags.some((tag) => tag.name === name)) {
			throw new StatementError('TAG_EXISTS', `Tag ${name} already exists`);
		}
		const tag: MockTag = {
			id: space.next_tag_id,
			name,
			fields: parseFieldList(parser),
			comment: '',
			created_at: Math.floor(Date.now() / 1000),
		};
		space.next_tag_id += 1;
		space.tags.push(tag);
		return queryResult(
			['message', 'tag_name'],
			[{ message: 'tag created', tag_name: name }],
		);
	}
	if (parser.acceptWord('EDGE')) {
		const space = requireWritable(ctx);
		const name = parser.identifier();
		if (space.edge_types.some((type) => type.name === name)) {
			throw new StatementError(
				'EDGE_TYPE_EXISTS',
				`Edge type ${name} already exists`,
			);
		}
		const edgeType: MockEdgeType = {
			id: space.next_edge_type_id,
			name,
			fields: parseFieldList(parser),
			comment: '',
			created_at: Math.floor(Date.now() / 1000),
		};
		space.next_edge_type_id += 1;
		space.edge_types.push(edgeType);
		return queryResult(
			['message', 'edge_type_name'],
			[{ message: 'edge type created', edge_type_name: name }],
		);
	}
	throw new StatementError(
		'UNSUPPORTED_STATEMENT',
		`CREATE ${statementHead(parser)} is not supported by the preview mock`,
	);
}

function readSpaceOptions(parser: Parser): string {
	let vidType = 'INT64';
	for (;;) {
		if (parser.acceptPunct(')')) break;
		const key = parser.identifier().toLowerCase();
		parser.expectOp('=');
		const value = parser.next();
		if (key === 'vid_type') vidType = value.text;
		if (parser.acceptPunct(',')) continue;
		parser.expectPunct(')');
		break;
	}
	return vidType;
}

function execDrop(parser: Parser, ctx: ExecContext): StatementResult {
	if (parser.acceptWord('SPACE')) {
		parser.acceptWord('IF');
		if (parser.isWord('EXISTS')) {
			parser.next();
		}
		const name = parser.identifier();
		const store = getStore();
		store.spaces = store.spaces.filter((space) => space.name !== name);
		store.sessions = store.sessions.filter(
			(session) => session.space_name !== name,
		);
		return queryResult(
			['message', 'space_name'],
			[{ message: 'space dropped', space_name: name }],
		);
	}
	if (parser.acceptWord('TAG')) {
		const space = requireWritable(ctx);
		const name = parser.identifier();
		requireTag(space, name);
		space.tags = space.tags.filter((tag) => tag.name !== name);
		space.vertices = space.vertices.filter((vertex) => vertex.tag !== name);
		return queryResult(['message'], [{ message: 'tag dropped' }]);
	}
	if (parser.acceptWord('EDGE')) {
		const space = requireWritable(ctx);
		const name = parser.identifier();
		requireEdgeType(space, name);
		space.edge_types = space.edge_types.filter((type) => type.name !== name);
		space.edges = space.edges.filter((edge) => edge.type !== name);
		return queryResult(['message'], [{ message: 'edge type dropped' }]);
	}
	throw new StatementError(
		'UNSUPPORTED_STATEMENT',
		`DROP ${statementHead(parser)} is not supported by the preview mock`,
	);
}

function execAlter(parser: Parser, ctx: ExecContext): StatementResult {
	const space = requireWritable(ctx);
	const kind = parser.acceptWord('TAG')
		? 'tag'
		: parser.acceptWord('EDGE')
			? 'edge'
			: null;
	if (!kind) {
		throw new StatementError(
			'UNSUPPORTED_STATEMENT',
			`ALTER ${statementHead(parser)} is not supported by the preview mock`,
		);
	}
	const name = parser.identifier();
	const fields =
		kind === 'tag'
			? requireTag(space, name).fields
			: requireEdgeType(space, name).fields;
	let added = 0;
	let dropped = 0;
	for (;;) {
		if (parser.acceptWord('ADD')) {
			for (const field of parseFieldList(parser)) {
				if (fields.some((entry) => entry.name === field.name)) continue;
				fields.push(field);
				added += 1;
			}
			continue;
		}
		if (parser.acceptWord('DROP')) {
			parser.expectPunct('(');
			for (;;) {
				const property = parser.identifier();
				const before = fields.length;
				for (let index = fields.length - 1; index >= 0; index -= 1) {
					if (fields[index].name === property) fields.splice(index, 1);
				}
				dropped += before - fields.length;
				if (parser.acceptPunct(',')) continue;
				parser.expectPunct(')');
				break;
			}
			continue;
		}
		break;
	}
	return queryResult(
		['message', 'added', 'dropped'],
		[{ message: 'schema altered', added, dropped }],
	);
}

// --- inserts --------------------------------------------------------------

function parsePropertyNames(parser: Parser): string[] {
	const names: string[] = [];
	if (!parser.acceptPunct('(')) return names;
	if (parser.acceptPunct(')')) return names;
	for (;;) {
		names.push(parser.identifier());
		if (parser.acceptPunct(',')) continue;
		parser.expectPunct(')');
		return names;
	}
}

function execInsert(parser: Parser, ctx: ExecContext): StatementResult {
	if (parser.acceptWord('VERTEX')) {
		const space = requireWritable(ctx);
		const tagName = parser.identifier();
		const tag = requireTag(space, tagName);
		const names = parsePropertyNames(parser);
		parser.expectWord('VALUES');
		for (;;) {
			const vid = parseVid(parser, ctx);
			parser.expectPunct(':');
			const values = parseValues(parser, ctx);
			const properties: Record<string, unknown> = {};
			names.forEach((name, index) => {
				properties[name] = coerceForField(
					values[index] ?? null,
					tag.fields.find((field) => field.name === name),
				);
			});
			for (const name of names) {
				if (!tag.fields.some((field) => field.name === name)) {
					throw new StatementError(
						'PROPERTY_NOT_FOUND',
						`Property ${name} does not exist on tag ${tagName}`,
					);
				}
			}
			const existing = space.vertices.find((vertex) => vertex.id === vid);
			if (existing) {
				Object.assign(existing.properties, properties);
			} else {
				space.vertices.push({ id: vid, tag: tagName, properties });
			}
			if (!parser.acceptPunct(',')) break;
		}
		refreshVectorIndexes(space);
		return emptyResult();
	}
	if (parser.acceptWord('EDGE')) {
		const space = requireWritable(ctx);
		const typeName = parser.identifier();
		const edgeType = requireEdgeType(space, typeName);
		const names = parsePropertyNames(parser);
		parser.expectWord('VALUES');
		const entries: {
			src: string;
			dst: string;
			rank: number;
			values: unknown[];
		}[] = [];
		for (;;) {
			const src = parseVid(parser, ctx);
			parser.expectOp('->');
			const dst = parseVid(parser, ctx);
			let rank = 0;
			if (parser.acceptPunct('@')) rank = Number(parseLiteral(parser));
			parser.expectPunct(':');
			entries.push({ src, dst, rank, values: parseValues(parser, ctx) });
			if (!parser.acceptPunct(',')) break;
		}
		for (const entry of entries) {
			for (const name of names) {
				if (!edgeType.fields.some((field) => field.name === name)) {
					throw new StatementError(
						'PROPERTY_NOT_FOUND',
						`Property ${name} does not exist on edge type ${typeName}`,
					);
				}
			}
			const properties: Record<string, unknown> = {};
			names.forEach((name, index) => {
				properties[name] = coerceForField(
					entry.values[index] ?? null,
					edgeType.fields.find((field) => field.name === name),
				);
			});
			const existing = space.edges.find(
				(edge) =>
					edge.src === entry.src &&
					edge.dst === entry.dst &&
					edge.type === typeName &&
					edge.rank === entry.rank,
			);
			if (existing) {
				Object.assign(existing.properties, properties);
			} else {
				space.edges.push({
					id: `e${space.edges.length + 1}`,
					type: typeName,
					src: entry.src,
					dst: entry.dst,
					rank: entry.rank,
					properties,
				});
			}
		}
		return emptyResult();
	}
	throw new StatementError(
		'UNSUPPORTED_STATEMENT',
		`INSERT ${statementHead(parser)} is not supported by the preview mock`,
	);
}

function parseValues(parser: Parser, ctx: ExecContext): unknown[] {
	const values: unknown[] = [];
	parser.expectPunct('(');
	if (parser.acceptPunct(')')) return values;
	for (;;) {
		values.push(resolveReference(parser, ctx));
		if (parser.acceptPunct(',')) continue;
		parser.expectPunct(')');
		return values;
	}
}

// --- updates / deletes ----------------------------------------------------

/** Read a vertex id without losing precision on large integers. */
function parseVid(parser: Parser, ctx: ExecContext): string {
	const token = parser.peek();
	if (token?.kind === 'number') {
		parser.next();
		return token.text;
	}
	if (token?.kind === 'string') {
		parser.next();
		return String(token.value);
	}
	if (token?.kind === 'punct' && token.text === '-') {
		parser.next();
		return `-${parser.next().text}`;
	}
	return String(resolveReference(parser, ctx) ?? '');
}

function parseAssignments(
	parser: Parser,
	ctx: ExecContext,
	fields: { name: string; data_type: string }[],
): Record<string, unknown> {
	const assignments: Record<string, unknown> = {};
	for (;;) {
		const name = parser.identifier();
		parser.expectOp('=');
		const value = resolveReference(parser, ctx);
		const field = fields.find((entry) => entry.name === name);
		if (!field) {
			throw new StatementError(
				'PROPERTY_NOT_FOUND',
				`Property ${name} is not declared by this schema`,
			);
		}
		assignments[name] = coerceForField(value, field);
		if (parser.acceptPunct(',')) continue;
		return assignments;
	}
}

function execUpdate(parser: Parser, ctx: ExecContext): StatementResult {
	if (parser.acceptWord('VERTEX')) {
		const space = requireWritable(ctx);
		const vid = parseVid(parser, ctx);
		const vertex = space.vertices.find((entry) => entry.id === vid);
		if (!vertex) {
			throw new StatementError(
				'VERTEX_NOT_FOUND',
				`Vertex ${vid} does not exist`,
			);
		}
		const tag = requireTag(space, vertex.tag);
		parser.expectWord('SET');
		Object.assign(vertex.properties, parseAssignments(parser, ctx, tag.fields));
		refreshVectorIndexes(space);
		return emptyResult();
	}
	if (parser.acceptWord('EDGE')) {
		const space = requireWritable(ctx);
		const src = parseVid(parser, ctx);
		parser.expectOp('->');
		const dst = parseVid(parser, ctx);
		let rank = 0;
		if (parser.acceptPunct('@')) rank = Number(parseLiteral(parser));
		parser.expectWord('OF');
		const typeName = parser.identifier();
		const edgeType = requireEdgeType(space, typeName);
		const edge = space.edges.find(
			(entry) =>
				entry.src === src &&
				entry.dst === dst &&
				entry.type === typeName &&
				entry.rank === rank,
		);
		if (!edge) {
			throw new StatementError(
				'EDGE_NOT_FOUND',
				`Edge ${src} -> ${dst} @${rank} of ${typeName} does not exist`,
			);
		}
		parser.expectWord('SET');
		Object.assign(
			edge.properties,
			parseAssignments(parser, ctx, edgeType.fields),
		);
		return emptyResult();
	}
	throw new StatementError(
		'UNSUPPORTED_STATEMENT',
		`UPDATE ${statementHead(parser)} is not supported by the preview mock`,
	);
}

function execDelete(parser: Parser, ctx: ExecContext): StatementResult {
	if (parser.acceptWord('VERTEX')) {
		const space = requireWritable(ctx);
		const vid = parseVid(parser, ctx);
		const vertex = space.vertices.find((entry) => entry.id === vid);
		if (!vertex) {
			throw new StatementError(
				'VERTEX_NOT_FOUND',
				`Vertex ${vid} does not exist`,
			);
		}
		let cascade = false;
		if (parser.acceptWord('WITH')) {
			parser.expectWord('EDGE');
			cascade = true;
		}
		const incident = space.edges.filter(
			(edge) => edge.src === vid || edge.dst === vid,
		);
		if (!cascade && incident.length > 0) {
			throw new StatementError(
				'EDGE_EXISTS',
				`Vertex ${vid} still has ${incident.length} edges; use WITH EDGE to cascade`,
			);
		}
		space.vertices = space.vertices.filter((entry) => entry.id !== vid);
		space.edges = space.edges.filter(
			(edge) => edge.src !== vid && edge.dst !== vid,
		);
		refreshVectorIndexes(space);
		return emptyResult();
	}
	if (parser.acceptWord('EDGE')) {
		const space = requireWritable(ctx);
		const src = parseVid(parser, ctx);
		parser.expectOp('->');
		const dst = parseVid(parser, ctx);
		let rank = 0;
		if (parser.acceptPunct('@')) rank = Number(parseLiteral(parser));
		let type: string | null = null;
		if (parser.acceptWord('OF')) type = parser.identifier();
		const before = space.edges.length;
		space.edges = space.edges.filter(
			(edge) =>
				!(
					edge.src === src &&
					edge.dst === dst &&
					edge.rank === rank &&
					(type === null || edge.type === type)
				),
		);
		if (space.edges.length === before) {
			throw new StatementError(
				'EDGE_NOT_FOUND',
				`Edge ${src} -> ${dst} @${rank} does not exist`,
			);
		}
		return emptyResult();
	}
	throw new StatementError(
		'UNSUPPORTED_STATEMENT',
		`DELETE ${statementHead(parser)} is not supported by the preview mock`,
	);
}

// --- match ----------------------------------------------------------------

interface NodePattern {
	variable: string | null;
	tag: string | null;
	properties: Record<string, unknown>;
}

interface RelPattern {
	variable: string | null;
	type: string | null;
	direction: 'OUT' | 'IN' | 'BOTH';
	maxHops: number;
}

type Binding = Record<string, MockVertex | MockEdge>;

function parseNodePattern(parser: Parser, ctx: ExecContext): NodePattern {
	parser.expectPunct('(');
	let variable: string | null = null;
	let tag: string | null = null;
	const properties: Record<string, unknown> = {};
	if (parser.peek()?.kind === 'word') {
		variable = parser.identifier();
	}
	if (parser.acceptPunct(':')) tag = parser.identifier();
	if (parser.acceptPunct('{')) {
		if (!parser.acceptPunct('}')) {
			for (;;) {
				const key = parser.identifier();
				parser.expectPunct(':');
				properties[key] = resolveReference(parser, ctx);
				if (parser.acceptPunct(',')) continue;
				parser.expectPunct('}');
				break;
			}
		}
	}
	parser.expectPunct(')');
	return { variable, tag, properties };
}

function parseRelPattern(parser: Parser): RelPattern | null {
	let direction: 'OUT' | 'IN' | 'BOTH';
	if (parser.acceptOp('<-')) direction = 'IN';
	else if (parser.acceptOp('-')) direction = 'OUT';
	else return null;
	let variable: string | null = null;
	let type: string | null = null;
	let maxHops = 1;
	if (parser.acceptPunct('[')) {
		if (parser.peek()?.kind === 'word') variable = parser.identifier();
		if (parser.acceptPunct(':')) type = parser.identifier();
		if (parser.acceptOp('*')) {
			const parseHop = (): number => {
				if (parser.acceptPunct('.')) return 1;
				const value = Number(parseLiteral(parser));
				return Number.isFinite(value) ? value : 1;
			};
			maxHops = parseHop();
			if (parser.acceptPunct('.')) {
				parser.acceptPunct('.');
				maxHops = Math.max(maxHops, parseHop());
			}
			maxHops = Math.max(1, Math.min(5, maxHops));
		}
		parser.expectPunct(']');
	}
	if (parser.acceptOp('->')) direction = 'OUT';
	else if (parser.acceptOp('-')) direction = direction === 'IN' ? 'IN' : 'BOTH';
	else parser.fail('Expected "-" or "->" after the relationship pattern');
	return { variable, type, direction, maxHops };
}

function nodeMatches(pattern: NodePattern, vertex: MockVertex): boolean {
	if (pattern.tag && vertex.tag !== pattern.tag) return false;
	for (const [key, value] of Object.entries(pattern.properties)) {
		if (vertex.properties[key] !== value) return false;
	}
	return true;
}

function expand(
	space: SpaceData,
	bindings: Binding[],
	fromVariable: string,
	rel: RelPattern,
	toPattern: NodePattern,
): Binding[] {
	const next: Binding[] = [];
	for (const binding of bindings) {
		const start = binding[fromVariable] as MockVertex;
		let frontier: { vertex: MockVertex; used: MockEdge[] }[] = [
			{ vertex: start, used: [] },
		];
		for (let hop = 0; hop < rel.maxHops; hop += 1) {
			const stepped: { vertex: MockVertex; used: MockEdge[] }[] = [];
			for (const entry of frontier) {
				for (const edge of space.edges) {
					if (rel.type && edge.type !== rel.type) continue;
					let other: string | null = null;
					if (rel.direction !== 'IN' && edge.src === entry.vertex.id)
						other = edge.dst;
					if (
						other === null &&
						rel.direction !== 'OUT' &&
						edge.dst === entry.vertex.id
					) {
						other = edge.src;
					}
					if (other === null) continue;
					if (entry.used.includes(edge)) continue;
					stepped.push({
						vertex: { id: other, tag: '', properties: {} },
						used: [...entry.used, edge],
					});
				}
			}
			frontier = stepped;
			for (const entry of frontier) {
				const target = space.vertices.find(
					(vertex) => vertex.id === entry.vertex.id,
				);
				if (!target || !nodeMatches(toPattern, target)) continue;
				const produced: Binding = {
					...binding,
					[toPattern.variable ?? '_end']: target,
				};
				const lastEdge = entry.used[entry.used.length - 1];
				if (rel.variable && lastEdge) produced[rel.variable] = lastEdge;
				next.push(produced);
			}
		}
	}
	return next;
}

interface WhereExpr {
	evaluate(binding: Binding): boolean;
}

function parseWhere(parser: Parser, ctx: ExecContext): WhereExpr {
	const parseOr = (): WhereExpr => {
		let left = parseAnd();
		while (parser.acceptWord('OR')) {
			const right = parseAnd();
			const previous = left;
			left = {
				evaluate: (binding) =>
					previous.evaluate(binding) || right.evaluate(binding),
			};
		}
		return left;
	};
	const parseAnd = (): WhereExpr => {
		let left = parseFactor();
		while (parser.acceptWord('AND')) {
			const right = parseFactor();
			const previous = left;
			left = {
				evaluate: (binding) =>
					previous.evaluate(binding) && right.evaluate(binding),
			};
		}
		return left;
	};
	const parseFactor = (): WhereExpr => {
		if (parser.acceptWord('NOT')) {
			const inner = parseFactor();
			return { evaluate: (binding) => !inner.evaluate(binding) };
		}
		if (parser.acceptPunct('(')) {
			const inner = parseOr();
			parser.expectPunct(')');
			return inner;
		}
		const variable = parser.identifier();
		parser.expectPunct('.');
		const property = parser.identifier();
		if (parser.acceptWord('IS')) {
			const negate = parser.acceptWord('NOT');
			parser.expectWord('NULL');
			return {
				evaluate: (binding) => {
					const value = propertyOf(binding[variable], property);
					return negate
						? value !== null && value !== undefined
						: value === null || value === undefined;
				},
			};
		}
		let operator: string;
		if (parser.acceptWord('CONTAINS')) operator = 'CONTAINS';
		else if (parser.acceptWord('STARTS')) {
			parser.expectWord('WITH');
			operator = 'STARTS WITH';
		} else if (parser.acceptWord('ENDS')) {
			parser.expectWord('WITH');
			operator = 'ENDS WITH';
		} else {
			const token = parser.next();
			if (token.kind !== 'op') parser.fail('Expected a comparison operator');
			operator = token.text;
		}
		const expected = resolveReference(parser, ctx);
		return {
			evaluate: (binding) =>
				compareValues(
					propertyOf(binding[variable], property),
					operator,
					expected,
				),
		};
	};
	return parseOr();
}

function propertyOf(
	value: MockVertex | MockEdge | undefined,
	property: string,
): unknown {
	if (!value) return undefined;
	// Identity columns are addressable like properties: `p.id` / `p.vid`.
	if ('id' in value && (property === 'id' || property === 'vid'))
		return value.id;
	if (property === 'tag' && 'tag' in value) return value.tag;
	if (property === 'type' && 'type' in value) return value.type;
	if (property === 'src' && 'src' in value) return value.src;
	if (property === 'dst' && 'dst' in value) return value.dst;
	if (property === 'rank' && 'rank' in value) return value.rank;
	return value.properties[property];
}

function compareValues(
	actual: unknown,
	operator: string,
	expected: unknown,
): boolean {
	const asNumber = (value: unknown): number | null =>
		typeof value === 'number' && Number.isFinite(value)
			? value
			: typeof value === 'string' &&
				  value.trim() !== '' &&
				  Number.isFinite(Number(value))
				? Number(value)
				: null;
	const leftNumber = asNumber(actual);
	const rightNumber = asNumber(expected);
	if (
		leftNumber !== null &&
		rightNumber !== null &&
		!Number.isNaN(rightNumber)
	) {
		switch (operator) {
			case '=':
			case '==':
				return leftNumber === rightNumber;
			case '!=':
				return leftNumber !== rightNumber;
			case '>':
				return leftNumber > rightNumber;
			case '<':
				return leftNumber < rightNumber;
			case '>=':
				return leftNumber >= rightNumber;
			case '<=':
				return leftNumber <= rightNumber;
		}
	}
	switch (operator) {
		case '=':
		case '==':
			return actual === expected;
		case '!=':
			return actual !== expected;
		case 'CONTAINS':
			return typeof actual === 'string' && actual.includes(String(expected));
		case 'STARTS WITH':
			return typeof actual === 'string' && actual.startsWith(String(expected));
		case 'ENDS WITH':
			return typeof actual === 'string' && actual.endsWith(String(expected));
		case '>':
			return typeof actual === 'string' && actual > String(expected);
		case '<':
			return typeof actual === 'string' && actual < String(expected);
		case '>=':
			return typeof actual === 'string' && actual >= String(expected);
		case '<=':
			return typeof actual === 'string' && actual <= String(expected);
		default:
			return false;
	}
}

interface ReturnItem {
	key: string;
	kind: 'variable' | 'property' | 'count';
	variable: string;
	property?: string;
}

function parseReturnItem(parser: Parser): ReturnItem {
	const variable = parser.identifier();
	let kind: 'variable' | 'property' | 'count' = 'variable';
	let property: string | undefined;
	let key = variable;
	if (parser.acceptPunct('.')) {
		property = parser.identifier();
		kind = 'property';
		key = `${variable}.${property}`;
	}
	if (parser.acceptWord('AS')) key = parser.identifier();
	return { key, kind, variable, property };
}

function execMatch(parser: Parser, ctx: ExecContext): StatementResult {
	const space = dataset(ctx);
	const first = parseNodePattern(parser, ctx);
	const nodes: NodePattern[] = [first];
	const rels: RelPattern[] = [];
	while (
		!parser.atEnd() &&
		!parser.isWord('WHERE', 'RETURN', 'ORDER', 'SKIP', 'LIMIT')
	) {
		const rel = parseRelPattern(parser);
		if (!rel) break;
		const target = parseNodePattern(parser, ctx);
		rels.push(rel);
		nodes.push(target);
	}
	let bindings: Binding[] = space.vertices
		.filter((vertex) => nodeMatches(first, vertex))
		.map((vertex) => ({ [first.variable ?? '_node']: vertex }));
	for (let index = 0; index < rels.length; index += 1) {
		bindings = expand(
			space,
			bindings,
			nodes[index].variable ?? '_node',
			rels[index],
			nodes[index + 1],
		);
	}
	if (parser.acceptWord('WHERE')) {
		const where = parseWhere(parser, ctx);
		bindings = bindings.filter((binding) => where.evaluate(binding));
	}
	if (!parser.acceptWord('RETURN')) {
		throw new StatementError(
			'UNSUPPORTED_STATEMENT',
			'MATCH without RETURN is not supported by the preview mock',
		);
	}
	const items: ReturnItem[] = [];
	let countOnly = false;
	for (;;) {
		if (parser.acceptWord('COUNT')) {
			parser.expectPunct('(');
			parser.acceptOp('*');
			parser.expectPunct(')');
			countOnly = true;
			items.push({ key: 'count', kind: 'count', variable: '' });
		} else {
			items.push(parseReturnItem(parser));
		}
		if (parser.acceptPunct(',')) continue;
		break;
	}
	const rows: Record<string, unknown>[] = [];
	if (countOnly) {
		rows.push({ count: bindings.length });
	} else {
		for (const binding of bindings) {
			const row: Record<string, unknown> = {};
			for (const item of items) {
				const value = binding[item.variable];
				if (item.kind === 'property') {
					row[item.key] = propertyOf(value, item.property ?? '') ?? null;
				} else if (value && 'src' in value) {
					row[item.key] = edgeWire(value as MockEdge);
				} else if (value) {
					row[item.key] = vertexWire(value as MockVertex);
				} else {
					row[item.key] = null;
				}
			}
			rows.push(row);
		}
	}
	if (parser.acceptWord('ORDER')) {
		parser.expectWord('BY');
		const sortItem = parseReturnItem(parser);
		const descending = parser.acceptWord('DESC');
		parser.acceptWord('ASC');
		rows.sort((left, right) => {
			const a = left[sortItem.key];
			const b = right[sortItem.key];
			const result = compareValues(a, '<', b)
				? -1
				: compareValues(a, '>', b)
					? 1
					: 0;
			return descending ? -result : result;
		});
	}
	if (parser.acceptWord('SKIP')) {
		const skip = Number(parseLiteral(parser));
		if (Number.isFinite(skip) && skip > 0) rows.splice(0, skip);
	}
	if (parser.acceptWord('LIMIT')) {
		const limit = Number(parseLiteral(parser));
		if (Number.isFinite(limit) && limit >= 0) rows.splice(limit);
	}
	const planNodes = 2 + rels.length + (items.length > 1 ? 1 : 0);
	return {
		columns: items.map((item) => item.key),
		rows,
		row_count: rows.length,
		plan_node_count: planNodes,
	};
}

// --- show / search --------------------------------------------------------

function execShow(parser: Parser, ctx: ExecContext): StatementResult {
	const store = getStore();
	if (parser.acceptWord('USERS')) {
		return queryResult(
			['username', 'role', 'status'],
			store.users.map((user) => ({
				username: user.username,
				role: user.role,
				status: user.status,
			})),
		);
	}
	if (parser.acceptWord('SPACES')) {
		return queryResult(
			['id', 'name', 'vid_type'],
			store.spaces.map((space, index) => ({
				id: index + 1,
				name: space.name,
				vid_type: space.vid_type,
			})),
		);
	}
	const space = dataset(ctx);
	if (parser.acceptWord('TAGS')) {
		return queryResult(
			['id', 'name', 'properties'],
			space.tags.map((tag) => ({
				id: tag.id,
				name: tag.name,
				properties: tag.fields.map(
					(field) => `${field.name} ${field.data_type}`,
				),
			})),
		);
	}
	if (parser.acceptWord('EDGE')) {
		parser.expectWord('TYPES');
		return queryResult(
			['id', 'name', 'properties'],
			space.edge_types.map((type) => ({
				id: type.id,
				name: type.name,
				properties: type.fields.map(
					(field) => `${field.name} ${field.data_type}`,
				),
			})),
		);
	}
	if (parser.acceptWord('INDEXES')) {
		return queryResult(
			['id', 'name', 'index_type', 'fields', 'status'],
			space.indexes.map((index) => ({
				id: index.id,
				name: index.name,
				index_type: index.index_type,
				fields: index.fields,
				status: index.status,
			})),
		);
	}
	if (parser.acceptWord('QUERIES')) {
		return queryResult(
			[
				'query_id',
				'session_id',
				'user_name',
				'space_name',
				'status',
				'duration_ms',
				'query',
			],
			store.queries.map((query) => ({ ...query })),
		);
	}
	throw new StatementError(
		'UNSUPPORTED_STATEMENT',
		`SHOW ${statementHead(parser)} is not supported by the preview mock`,
	);
}

function execSearch(parser: Parser, ctx: ExecContext): StatementResult {
	const space = dataset(ctx);
	if (parser.acceptWord('INDEX')) {
		const indexName = parser.identifier();
		const index = findFulltextIndex(indexName);
		if (!index) {
			throw new StatementError(
				'INDEX_NOT_FOUND',
				`Fulltext index ${indexName} does not exist`,
			);
		}
		parser.expectWord('MATCH');
		const text = String(parseLiteral(parser) ?? '');
		let limit = 10;
		if (parser.acceptWord('LIMIT')) limit = Number(parseLiteral(parser));
		const hits = searchFulltext({ index, space, text, limit });
		return queryResult(
			['doc_id', 'score', 'highlights'],
			hits.map((hit) => ({ ...hit })),
		);
	}
	if (parser.acceptWord('VECTOR')) {
		const indexName = parser.identifier();
		const index = findVectorIndex(indexName);
		if (!index) {
			throw new StatementError(
				'INDEX_NOT_FOUND',
				`Vector index ${indexName} does not exist`,
			);
		}
		parser.expectWord('WITH');
		let vector: number[] | null = null;
		let text: string | null = null;
		if (parser.acceptWord('VECTOR')) {
			parser.expectOp('=');
			parser.expectPunct('[');
			vector = [];
			if (!parser.acceptPunct(']')) {
				for (;;) {
					vector.push(Number(parseLiteral(parser)));
					if (parser.acceptPunct(',')) continue;
					parser.expectPunct(']');
					break;
				}
			}
		} else if (parser.acceptWord('TEXT')) {
			parser.expectOp('=');
			text = String(parseLiteral(parser) ?? '');
		} else {
			parser.fail('Expected VECTOR or TEXT after WITH');
		}
		let limit = 10;
		if (parser.acceptWord('LIMIT')) limit = Number(parseLiteral(parser));
		const hits = searchVector({ index, vector, text, limit });
		return queryResult(
			['id', 'score', 'payload'],
			hits.map((hit) => ({
				id: hit.doc_id,
				score: hit.score,
				payload: hit.payload,
			})),
		);
	}
	throw new StatementError(
		'UNSUPPORTED_STATEMENT',
		`SEARCH ${statementHead(parser)} is not supported by the preview mock`,
	);
}

// --- explain --------------------------------------------------------------

interface PlanDescription {
	text: string;
	nodes: number;
}

const PLAN_WIDTHS = [4, 16, 10, 48, 48, 16];
const PLAN_COLUMNS = [
	'id',
	'name',
	'deps',
	'profiling_data',
	'operator_info',
	'output_var',
];

function planRow(cells: string[]): string {
	return `| ${cells
		.map((cell, index) => {
			const width = PLAN_WIDTHS[index] ?? cell.length;
			const clipped =
				cell.length > width ? `${cell.slice(0, width - 3)}...` : cell;
			return index === 0 ? clipped.padStart(width) : clipped.padEnd(width);
		})
		.join(' | ')} |`;
}

export function planFor(statement: string): PlanDescription {
	const upper = statement.trim().toUpperCase();
	const separator = `+${PLAN_WIDTHS.map((width) => '-'.repeat(width + 2)).join('+')}+`;
	const lines: string[] = [
		'Execution Model: Batch Pull',
		'Parallel Workers: requested=1',
		'',
		separator,
		planRow(PLAN_COLUMNS),
		separator,
	];
	if (upper.startsWith('MATCH')) {
		const tag =
			/:\s*([A-Za-z_][A-Za-z0-9_]*)/.exec(statement)?.[1] ?? 'unknown';
		lines.push(
			planRow(['0', 'ResultSink', '1', '-', 'est_rows:6', '__Value_2']),
		);
		lines.push(separator);
		lines.push(planRow(['1', 'Project', '2', '-', 'items:1', '__Project_1']));
		lines.push(separator);
		lines.push(
			planRow(['2', 'Filter', '3', '-', 'predicate:<where>', '__Filter_1']),
		);
		lines.push(separator);
		lines.push(
			planRow([
				'3',
				'ScanVertices',
				'-',
				'-',
				`table:${tag},est_rows:128`,
				'__Value_0',
			]),
		);
		lines.push(separator);
		return { text: lines.join('\n'), nodes: 4 };
	}
	if (upper.startsWith('SEARCH')) {
		lines.push(
			planRow(['0', 'ResultSink', '1', '-', 'est_rows:10', '__Value_1']),
		);
		lines.push(separator);
		lines.push(
			planRow(['1', 'VectorSearch', '-', '-', 'top_k:10', '__Value_0']),
		);
		lines.push(separator);
		return { text: lines.join('\n'), nodes: 2 };
	}
	lines.push(
		planRow([
			'0',
			'ResultSink',
			'-',
			'-',
			`statement:${upper.split(/\s+/).slice(0, 2).join(' ')},est_rows:0`,
			'__Value_0',
		]),
	);
	lines.push(separator);
	return { text: lines.join('\n'), nodes: 1 };
}

/**
 * Parse and bind a statement without keeping its effects.
 *
 * Validation runs the real parser and executor against a snapshot of the store
 * and restores it afterwards, so an INSERT probed from the console cannot land
 * in the dataset while a genuine syntax or schema error still surfaces.
 */
export function validateStatement(
	statement: string,
	ctx: ExecContext,
): { valid: boolean; message: string; estimatedRows: number | null } {
	const snapshot = snapshotStore();
	try {
		const result = runStatement(statement, ctx);
		return {
			valid: true,
			message: `Statement is valid (${result.row_count} rows estimated)`,
			estimatedRows: result.row_count,
		};
	} catch (error) {
		return {
			valid: false,
			message: error instanceof Error ? error.message : 'Statement is invalid',
			estimatedRows: null,
		};
	} finally {
		restoreStore(snapshot);
	}
}
