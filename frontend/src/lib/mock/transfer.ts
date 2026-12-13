/**
 * File import/export for the preview backend.
 *
 * Both endpoints are multipart/streaming transports, so they bypass the typed
 * JSON client and are served by `mockRawFetch`. Import applies rows to the
 * in-memory store, which makes the transfer page (upload → data browser → export
 * of the same rows) debuggable without a backend.
 */

import { runStatement, StatementError } from './engine';
import {
	defaultSession,
	findSpace,
	getStore,
	isoNow,
	nextId,
	type SpaceData,
} from './store';
import type { MockVertex } from './fixtures';

interface ParsedRow {
	values: Record<string, unknown>;
	/** 1-based line number in the uploaded file, used for error reporting. */
	line: number;
}

function parseCsv(text: string): { headers: string[]; rows: ParsedRow[] } {
	const lines = text.split(/\r?\n/).filter((line) => line.trim() !== '');
	if (lines.length === 0) return { headers: [], rows: [] };
	const parseLine = (line: string): string[] => {
		const cells: string[] = [];
		let current = '';
		let quoted = false;
		for (let index = 0; index < line.length; index += 1) {
			const char = line[index];
			if (quoted) {
				if (char === '"' && line[index + 1] === '"') {
					current += '"';
					index += 1;
				} else if (char === '"') {
					quoted = false;
				} else {
					current += char;
				}
				continue;
			}
			if (char === '"') {
				quoted = true;
				continue;
			}
			if (char === ',') {
				cells.push(current);
				current = '';
				continue;
			}
			current += char;
		}
		cells.push(current);
		return cells.map((cell) => cell.trim());
	};
	const headers = parseLine(lines[0]);
	const rows: ParsedRow[] = [];
	for (let index = 1; index < lines.length; index += 1) {
		const cells = parseLine(lines[index]);
		const values: Record<string, unknown> = {};
		headers.forEach((header, position) => {
			values[header] = cells[position] ?? '';
		});
		rows.push({ values, line: index + 1 });
	}
	return { headers, rows };
}

function parseJsonl(text: string): { headers: string[]; rows: ParsedRow[] } {
	const rows: ParsedRow[] = [];
	const headers = new Set<string>();
	text.split(/\r?\n/).forEach((line, index) => {
		if (line.trim() === '') return;
		const parsed = JSON.parse(line) as Record<string, unknown>;
		for (const key of Object.keys(parsed)) headers.add(key);
		rows.push({ values: parsed, line: index + 1 });
	});
	return { headers: [...headers], rows };
}

function parseJson(text: string): { headers: string[]; rows: ParsedRow[] } {
	const parsed = JSON.parse(text) as unknown;
	if (!Array.isArray(parsed)) {
		throw new Error('JSON import expects an array of objects');
	}
	const rows: ParsedRow[] = parsed.map((entry, index) => ({
		values: entry as Record<string, unknown>,
		line: index + 1,
	}));
	const headers = new Set<string>();
	for (const row of rows)
		for (const key of Object.keys(row.values)) headers.add(key);
	return { headers: [...headers], rows };
}

function parseUpload(
	text: string,
	format: string,
): { headers: string[]; rows: ParsedRow[] } {
	const normalized = format.toLowerCase();
	if (normalized.includes('jsonl') || normalized === 'ndjson')
		return parseJsonl(text);
	if (normalized.includes('json')) return parseJson(text);
	return parseCsv(text);
}

const RESERVED_KEYS = new Set([
	'id',
	'vid',
	'vertex_id',
	'src',
	'dst',
	'src_vid',
	'dst_vid',
	'edge_type',
	'type',
	'rank',
]);

function takeId(values: Record<string, unknown>): string | null {
	for (const key of ['id', 'vid', 'vertex_id']) {
		const value = values[key];
		if (typeof value === 'string' && value !== '') return value;
		if (typeof value === 'number' && Number.isFinite(value))
			return String(value);
	}
	return null;
}

function takeEndpoint(
	values: Record<string, unknown>,
	keys: string[],
): string | null {
	for (const key of keys) {
		const value = values[key];
		if (typeof value === 'string' && value !== '') return value;
		if (typeof value === 'number' && Number.isFinite(value))
			return String(value);
	}
	return null;
}

function applyTagRows(
	space: SpaceData,
	targetName: string,
	rows: ParsedRow[],
): { imported: number; failed: number } {
	let imported = 0;
	const failed = 0;
	for (const row of rows) {
		const properties: Record<string, unknown> = {};
		for (const [key, value] of Object.entries(row.values)) {
			if (RESERVED_KEYS.has(key)) continue;
			properties[key] = value;
		}
		const vid =
			takeId(row.values) ?? `imported-${space.vertices.length + imported + 1}`;
		const vertex: MockVertex = { id: vid, tag: targetName, properties };
		const existing = space.vertices.find((entry) => entry.id === vid);
		if (existing) Object.assign(existing.properties, properties);
		else space.vertices.push(vertex);
		imported += 1;
	}
	return { imported, failed };
}

function applyEdgeRows(
	space: SpaceData,
	targetName: string,
	rows: ParsedRow[],
): { imported: number; failed: number } {
	let imported = 0;
	let failed = 0;
	for (const row of rows) {
		const src = takeEndpoint(row.values, ['src', 'src_vid', 'source']);
		const dst = takeEndpoint(row.values, ['dst', 'dst_vid', 'target']);
		if (src === null || dst === null) {
			failed += 1;
			continue;
		}
		const properties: Record<string, unknown> = {};
		for (const [key, value] of Object.entries(row.values)) {
			if (RESERVED_KEYS.has(key)) continue;
			properties[key] = value;
		}
		const rank =
			typeof row.values['rank'] === 'number'
				? (row.values['rank'] as number)
				: 0;
		const existing = space.edges.find(
			(edge) =>
				edge.src === src &&
				edge.dst === dst &&
				edge.type === targetName &&
				edge.rank === rank,
		);
		if (existing) {
			Object.assign(existing.properties, properties);
		} else {
			space.edges.push({
				id: `e${space.edges.length + 1}`,
				type: targetName,
				src,
				dst,
				rank,
				properties,
			});
		}
		imported += 1;
	}
	return { imported, failed };
}

/** Handle `POST /v1/import` (multipart form with a single file part). */
export async function importTransfer(form: FormData): Promise<unknown> {
	const spaceName = String(form.get('space') ?? '');
	const format = String(form.get('format') ?? 'csv');
	const targetType = String(form.get('target_type') ?? 'tag');
	const targetName = String(form.get('target_name') ?? '');
	const file = form.get('file');
	if (!(file instanceof File)) {
		throw new Error('Import request is missing the file part');
	}
	const space = findSpace(spaceName);
	if (!space) throw new Error(`Space ${spaceName} does not exist`);
	if (!targetName) throw new Error('Import request is missing target_name');
	if (
		targetType === 'tag' &&
		!space.tags.some((tag) => tag.name === targetName)
	) {
		throw new Error(`Tag ${targetName} does not exist`);
	}
	if (
		targetType === 'edge' &&
		!space.edge_types.some((type) => type.name === targetName)
	) {
		throw new Error(`Edge type ${targetName} does not exist`);
	}
	const { rows } = parseUpload(await file.text(), format);
	const outcome =
		targetType === 'edge'
			? applyEdgeRows(space, targetName, rows)
			: applyTagRows(space, targetName, rows);
	const jobId = `mock-import-${nextId('import')}`;
	const record = {
		job_id: jobId,
		space: space.name,
		status: 'completed',
		rows_imported: outcome.imported,
		rows_failed: outcome.failed,
		started_at: isoNow(-1500),
		completed_at: isoNow(),
	};
	getStore().imports.push(record);
	return {
		...record,
		target_type: targetType,
		target_name: targetName,
	};
}

function csvCell(value: unknown): string {
	if (value === null || value === undefined) return '';
	if (typeof value === 'object')
		return `"${JSON.stringify(value).replace(/"/g, '""')}"`;
	const text = String(value);
	return /[",\n]/.test(text) ? `"${text.replace(/"/g, '""')}"` : text;
}

/** Handle `GET /v1/export` by re-running the statement and serializing rows. */
export function exportTransfer(search: URLSearchParams): Response {
	const query = search.get('query') ?? '';
	const format = (search.get('format') ?? 'csv').toLowerCase();
	const session = defaultSession();
	const ctx = {
		session,
		parameters: {},
		sessionVariables: session.variables,
	};
	let columns: string[];
	let rows: Record<string, unknown>[];
	try {
		const result = runStatement(query, ctx);
		columns = result.columns;
		rows = result.rows;
	} catch (error) {
		const message =
			error instanceof StatementError || error instanceof Error
				? error.message
				: 'Export failed';
		const code = (error as { code?: string }).code ?? 'EXPORT_FAILED';
		return new Response(JSON.stringify({ error: { code, message } }), {
			status: 400,
			headers: { 'content-type': 'application/json' },
		});
	}
	const body =
		format === 'jsonl'
			? rows.map((row) => JSON.stringify(row)).join('\n') +
				(rows.length ? '\n' : '')
			: [
					columns.join(','),
					...rows.map((row) =>
						columns.map((column) => csvCell(row[column])).join(','),
					),
				].join('\n') + '\n';
	const filename = `export_${Date.now()}.${format === 'jsonl' ? 'jsonl' : 'csv'}`;
	return new Response(body, {
		status: 200,
		headers: {
			'content-type':
				format === 'jsonl' ? 'application/x-ndjson' : 'text/csv; charset=utf-8',
			'content-disposition': `attachment; filename="${filename}"`,
		},
	});
}
