/**
 * Mock handlers for auth and session endpoints (`/v1/auth/**`, `/v1/health`,
 * `/v1/sessions**`).
 *
 * Sessions live in the store, so session variables, the transaction page and
 * the query channel all observe the same login instead of three fixtures.
 */

import { MockFailure, type MockEntry, type MockRegistry } from '../index';
import {
	createSession,
	datasetForSession,
	defaultSession,
	findSession,
	getStore,
	isoNow,
	latestSession,
	nowSeconds,
	removeSession,
	requireSession,
} from '../store';

interface LoginBody {
	username?: unknown;
	password?: unknown;
}

/** Page window bounds shared with the backend contract. */
const MAX_PAGE_SIZE = 200;

function readInt(value: unknown, fallback: number): number {
	const numeric = Number(value);
	return Number.isFinite(numeric) && numeric >= 0
		? Math.floor(numeric)
		: fallback;
}

/** `null` means "every row", matching the optional backend limit. */
function readLimit(value: unknown): number | null {
	if (value === undefined) return null;
	const limit = readInt(value, Number.NaN);
	if (Number.isNaN(limit) || limit < 1 || limit > MAX_PAGE_SIZE) {
		throw new MockFailure(
			400,
			'INVALID_PAGE_SIZE',
			`limit must be between 1 and ${MAX_PAGE_SIZE}`,
		);
	}
	return limit;
}

function sessionPayload(sessionId: number) {
	const session = requireSession(sessionId);
	return {
		session_id: session.session_id,
		username: session.username,
		space_name: session.space_name,
		graph_addr: session.graph_addr,
		timezone: session.timezone,
		created_at: session.created_at,
	};
}

export const connectionHandlers: MockRegistry = {
	'POST /v1/auth/login': ((ctx) => {
		const body = (ctx.body ?? {}) as LoginBody;
		const username = typeof body.username === 'string' ? body.username : 'demo';
		const user = getStore().users.find((entry) => entry.username === username);
		if (!user) {
			throw new MockFailure(401, 'AUTH_FAILED', 'Unknown user (mock fixture)');
		}
		if (user.status !== 'enabled') {
			throw new MockFailure(
				403,
				'account_locked',
				`User ${username} is ${user.status}`,
			);
		}
		if (body.password === 'wrong') {
			throw new MockFailure(
				401,
				'AUTH_FAILED',
				'Invalid username or password (mock fixture)',
			);
		}
		const session = createSession(
			user.username,
			getStore().spaces[0]?.name ?? 'social',
		);
		user.last_active = isoNow();
		return {
			session_id: session.session_id,
			username: session.username,
			expires_at: nowSeconds() + 3600,
			role: user.role,
			display_role: user.role,
		};
	}) satisfies MockEntry,

	'POST /v1/auth/logout': ((ctx) => {
		const body = (ctx.body ?? {}) as { session_id?: unknown };
		const session = findSession(
			typeof body.session_id === 'number' ? body.session_id : undefined,
		);
		if (session) removeSession(session.session_id);
		return { success: true };
	}) satisfies MockEntry,

	'GET /v1/auth/me': (() => {
		const session = latestSession() ?? defaultSession();
		const user = getStore().users.find(
			(entry) => entry.username === session.username,
		);
		return {
			username: session.username,
			role: user?.role ?? 'VIEWER',
			display_role: user?.role ?? 'VIEWER',
			roles: [user?.role ?? 'VIEWER'],
		};
	}) satisfies MockEntry,

	'GET /v1/health': {
		status: 'ok',
		version: '0.1.0',
		uptime: 86400,
	} satisfies MockEntry,

	'POST /v1/sessions': ((ctx) => {
		const body = (ctx.body ?? {}) as { username?: unknown };
		const username = typeof body.username === 'string' ? body.username : 'demo';
		const session = createSession(
			username,
			getStore().spaces[0]?.name ?? 'social',
		);
		return sessionPayload(session.session_id);
	}) satisfies MockEntry,

	'GET /v1/sessions': ((ctx) => {
		const query = typeof ctx.query.q === 'string' ? ctx.query.q.toLowerCase() : '';
		const limit = readLimit(ctx.query.limit);
		const offset = readInt(ctx.query.offset, 0);
		const rows = getStore()
			.sessions.filter(
				(session) =>
					!query ||
					session.username.toLowerCase().includes(query) ||
					session.space_name.toLowerCase().includes(query),
			)
			.sort((left, right) => left.session_id - right.session_id)
			.map((session) => ({
				session_id: session.session_id,
				username: session.username,
				space_name: session.space_name,
				graph_addr: session.graph_addr,
				timezone: session.timezone,
				active_queries: getStore().queries.filter(
					(entry) =>
						entry.session_id === session.session_id && entry.status === 'running',
				).length,
				has_transaction: session.transaction_id !== null,
			}));
		return {
			sessions: limit === null ? rows.slice(offset) : rows.slice(offset, offset + limit),
			total: rows.length,
		};
	}) satisfies MockEntry,

	'GET /v1/sessions/{id}': ((ctx) =>
		sessionPayload(Number(ctx.path.id ?? 0))) satisfies MockEntry,

	'DELETE /v1/sessions/{id}': ((ctx) => {
		removeSession(Number(ctx.path.id ?? 0));
		return { success: true };
	}) satisfies MockEntry,

	'GET /v1/sessions/{id}/variables': ((ctx) => {
		const session = requireSession(Number(ctx.path.id ?? 0));
		return { variables: { ...session.variables } };
	}) satisfies MockEntry,

	'POST /v1/sessions/{id}/variables': ((ctx) => {
		const session = requireSession(Number(ctx.path.id ?? 0));
		const body = (ctx.body ?? {}) as { name?: unknown; value?: unknown };
		const name = String(body.name ?? '');
		session.variables[name] = body.value ?? null;
		return {
			session_id: session.session_id,
			name,
			value: session.variables[name],
		};
	}) satisfies MockEntry,

	'DELETE /v1/sessions/{id}/variables/{name}': ((ctx) => {
		const session = requireSession(Number(ctx.path.id ?? 0));
		delete session.variables[String(ctx.path.name ?? '')];
		return { success: true };
	}) satisfies MockEntry,

	'GET /v1/statistics/sessions/{id}': ((ctx) => {
		const session = requireSession(Number(ctx.path.id ?? 0));
		return {
			session_id: session.session_id,
			username: session.username,
			space_name: session.space_name,
			vertices: datasetForSession(session).vertices.length,
			transaction_id: session.transaction_id,
		};
	}) satisfies MockEntry,
};
