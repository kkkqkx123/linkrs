/**
 * Mock handlers for user management endpoints (`/v1/users**`).
 *
 * Users live in the store: create, enable/disable, role changes and deletion
 * are visible to the users page and to login (a disabled account cannot sign
 * in), instead of every call returning `{success: true}`.
 */

import { MockFailure, type MockEntry, type MockRegistry } from '../index';
import { faultFor } from '../scenario';
import { getStore, isoNow } from '../store';

function requireUser(name: string) {
	const user = getStore().users.find((entry) => entry.username === name);
	if (!user) {
		throw new MockFailure(404, 'USER_NOT_FOUND', `User ${name} does not exist`);
	}
	return user;
}

/** Page window bounds shared with the backend contract. */
const MAX_PAGE_SIZE = 200;

function readInt(value: unknown, fallback: number): number {
	const numeric = Number(value);
	return Number.isFinite(numeric) && numeric >= 0
		? Math.floor(numeric)
		: fallback;
}

function readWindow(query: { limit?: unknown; offset?: unknown }) {
	const rawLimit = query.limit;
	const limit =
		rawLimit === undefined ? null : readInt(rawLimit, Number.NaN);
	if (limit !== null && (Number.isNaN(limit) || limit < 1 || limit > MAX_PAGE_SIZE)) {
		throw new MockFailure(
			400,
			'INVALID_PAGE_SIZE',
			`limit must be between 1 and ${MAX_PAGE_SIZE}`,
		);
	}
	return { limit, offset: readInt(query.offset, 0) };
}

export const usersHandlers: MockRegistry = {
	'GET /v1/users': ((ctx) => {
		const fault = faultFor('schema');
		if (fault) throw new MockFailure(fault.status, fault.code, fault.message);
		const query = typeof ctx.query.q === 'string' ? ctx.query.q.toLowerCase() : '';
		const role = typeof ctx.query.role === 'string' ? ctx.query.role : '';
		const status = typeof ctx.query.status === 'string' ? ctx.query.status : '';
		const { limit, offset } = readWindow(ctx.query);
		const rows = getStore()
			.users.filter(
				(user) =>
					(!query || user.username.toLowerCase().includes(query)) &&
					(!role || user.role === role) &&
					(!status || user.status === status),
			)
			.sort((left, right) => left.username.localeCompare(right.username))
			.map((user) => ({ ...user }));
		const page = limit === null ? rows.slice(offset) : rows.slice(offset, offset + limit);
		return { users: page, total: rows.length };
	}) satisfies MockEntry,

	'POST /v1/users': ((ctx) => {
		const body = (ctx.body ?? {}) as { username?: unknown; role?: unknown };
		const username = String(body.username ?? '');
		if (!username) {
			throw new MockFailure(400, 'INVALID_REQUEST', 'Username is required');
		}
		if (getStore().users.some((user) => user.username === username)) {
			throw new MockFailure(
				409,
				'USER_EXISTS',
				`User ${username} already exists`,
			);
		}
		getStore().users.push({
			username,
			role: String(body.role ?? 'VIEWER'),
			status: 'enabled',
			last_active: isoNow(),
		});
		return { success: true, username };
	}) satisfies MockEntry,

	'POST /v1/users/{name}/password': ((ctx) => {
		requireUser(String(ctx.path.name ?? ''));
		return { success: true };
	}) satisfies MockEntry,

	'POST /v1/users/{name}/enable': ((ctx) => {
		requireUser(String(ctx.path.name ?? '')).status = 'enabled';
		return { success: true, status: 'enabled' };
	}) satisfies MockEntry,

	'POST /v1/users/{name}/disable': ((ctx) => {
		const name = String(ctx.path.name ?? '');
		if (name === 'root') {
			throw new MockFailure(
				409,
				'PROTECTED_USER',
				'The root user cannot be disabled',
			);
		}
		requireUser(name).status = 'disabled';
		return { success: true, status: 'disabled' };
	}) satisfies MockEntry,

	'POST /v1/users/{name}/grant': ((ctx) => {
		const body = (ctx.body ?? {}) as { role?: unknown };
		const user = requireUser(String(ctx.path.name ?? ''));
		user.role = String(body.role ?? user.role).toUpperCase();
		return { success: true, role: user.role };
	}) satisfies MockEntry,

	'POST /v1/users/{name}/revoke': ((ctx) => {
		const user = requireUser(String(ctx.path.name ?? ''));
		return { success: true, role: user.role };
	}) satisfies MockEntry,

	'DELETE /v1/users/{name}': ((ctx) => {
		const name = String(ctx.path.name ?? '');
		if (name === 'root') {
			throw new MockFailure(
				409,
				'PROTECTED_USER',
				'The root user cannot be deleted',
			);
		}
		requireUser(name);
		const store = getStore();
		store.users = store.users.filter((user) => user.username !== name);
		store.sessions = store.sessions.filter(
			(session) => session.username !== name,
		);
		return { success: true };
	}) satisfies MockEntry,
};
