/**
 * User management service with HTTP-first and query-channel fallback.
 *
 * New `/v1/users` endpoints are preferred when the backend provides them.
 * `SHOW USERS` and user DDL statements remain available so the users page
 * stays usable against older backends with limited fields.
 */
import { ApiError, call, client } from '$lib/api/client';
import { queryService } from '$services/query';

export interface ManagedUser {
	username: string;
	role: string | null;
	status: string | null;
	lastActive: string | null;
}

export interface UserListParams {
	page: number;
	pageSize: number;
	q?: string;
	role?: string;
	status?: string;
}

export interface UserListResult {
	users: ManagedUser[];
	/** Rows matching the filters, independent of the page window. */
	total: number;
	/**
	 * Whether the rows are one server page. The query-channel fallback can
	 * only list everything at once, so the page filters and pages locally.
	 */
	serverPaged: boolean;
}

function asRecord(value: unknown): Record<string, unknown> {
	return (value ?? {}) as Record<string, unknown>;
}

function text(value: unknown): string | null {
	return typeof value === 'string' && value ? value : null;
}

function normalizeUser(record: Record<string, unknown>): ManagedUser {
	return {
		username:
			text(record.username) ?? text(record.name) ?? text(record.user) ?? '',
		role:
			text(record.role) ??
			text(record.display_role) ??
			text(record.displayRole),
		status: text(record.status),
		lastActive:
			text(record.last_active) ??
			text(record.lastActive) ??
			text(record.last_active_at),
	};
}

function rowsFromQueryResult(data: unknown): ManagedUser[] {
	const record = asRecord(data);
	const rows = Array.isArray(record.rows)
		? (record.rows as Array<Record<string, unknown>>)
		: [];
	return rows.map((row) => normalizeUser(row)).filter((user) => user.username);
}

function quoteLiteral(value: string): string {
	return `'${value.replace(/'/g, "''")}'`;
}

function quoteIdent(value: string): string {
	if (/^[A-Za-z_][A-Za-z0-9_]*$/.test(value)) return value;
	return `"${value.replace(/"/g, '')}"`;
}

interface UserListPayload {
	users?: Array<Record<string, unknown>>;
	data?: Array<Record<string, unknown>>;
	total?: number;
}

async function listViaHttp(
	params: UserListParams,
): Promise<{ users: ManagedUser[]; total: number }> {
	const payload = await call<UserListPayload>(
		client.GET('/v1/users', {
			params: {
				query: {
					limit: params.pageSize,
					offset: (params.page - 1) * params.pageSize,
					q: params.q || undefined,
					role: params.role || undefined,
					status: params.status || undefined,
				},
			},
		}),
	);
	const record = asRecord(payload);
	const raw = Array.isArray(record.users)
		? (record.users as Array<Record<string, unknown>>)
		: Array.isArray(record.data)
			? (record.data as Array<Record<string, unknown>>)
			: [];
	const users = raw.map(normalizeUser);
	return {
		users,
		total:
			typeof record.total === 'number' && Number.isFinite(record.total)
				? record.total
				: users.length,
	};
}

async function listViaQuery(): Promise<ManagedUser[]> {
	const response = await queryService.execute({ query: 'SHOW USERS' });
	if (!response.success || !response.data) {
		throw new ApiError(
			response.error?.message ?? 'SHOW USERS failed',
			0,
			response.error?.code ?? 'EXECUTION_ERROR',
		);
	}
	return rowsFromQueryResult(response.data);
}

async function runAdminStatement(query: string): Promise<void> {
	const response = await queryService.execute({ query });
	if (!response.success) {
		throw new ApiError(
			response.error?.message ?? 'Statement failed',
			0,
			response.error?.code ?? 'EXECUTION_ERROR',
		);
	}
}

export const usersService = {
	list: async (params: UserListParams): Promise<UserListResult> => {
		try {
			const page = await listViaHttp(params);
			return { ...page, serverPaged: true };
		} catch {
			const users = await listViaQuery();
			return { users, total: users.length, serverPaged: false };
		}
	},

	create: async (username: string, password: string): Promise<void> => {
		try {
			await call(client.POST('/v1/users', { body: { username, password } }));
		} catch {
			await runAdminStatement(
				`CREATE USER ${quoteIdent(username)} WITH PASSWORD ${quoteLiteral(password)}`,
			);
		}
	},

	resetPassword: async (username: string, password: string): Promise<void> => {
		try {
			await call(
				client.POST('/v1/users/{name}/password', {
					params: { path: { name: username } },
					body: { password },
				}),
			);
		} catch {
			await runAdminStatement(
				`ALTER USER ${quoteIdent(username)} WITH PASSWORD ${quoteLiteral(password)}`,
			);
		}
	},

	setEnabled: async (username: string, enabled: boolean): Promise<void> => {
		if (enabled) {
			await call(
				client.POST('/v1/users/{name}/enable', {
					params: { path: { name: username } },
				}),
			);
		} else {
			await call(
				client.POST('/v1/users/{name}/disable', {
					params: { path: { name: username } },
				}),
			);
		}
	},

	grant: async (
		username: string,
		role: string,
		space: string,
	): Promise<void> => {
		const normalizedRole = role.toUpperCase();
		try {
			await call(
				client.POST('/v1/users/{name}/grant', {
					params: { path: { name: username } },
					body: { role: normalizedRole, space },
				}),
			);
		} catch {
			await runAdminStatement(
				`GRANT ${normalizedRole} ON ${quoteIdent(space)} TO ${quoteIdent(username)}`,
			);
		}
	},

	revoke: async (
		username: string,
		role: string,
		space: string,
	): Promise<void> => {
		const normalizedRole = role.toUpperCase();
		try {
			await call(
				client.POST('/v1/users/{name}/revoke', {
					params: { path: { name: username } },
					body: { space },
				}),
			);
		} catch {
			await runAdminStatement(
				`REVOKE ${normalizedRole} ON ${quoteIdent(space)} FROM ${quoteIdent(username)}`,
			);
		}
	},

	drop: async (username: string): Promise<void> => {
		try {
			await call(
				client.DELETE('/v1/users/{name}', { params: { path: { name: username } } }),
			);
		} catch {
			await runAdminStatement(`DROP USER ${quoteIdent(username)}`);
		}
	},

	changeOwnPassword: async (
		oldPassword: string,
		newPassword: string,
	): Promise<void> => {
		const response = await queryService.execute({
			query: `CHANGE PASSWORD ${quoteLiteral(oldPassword)} TO ${quoteLiteral(newPassword)}`,
		});
		if (!response.success) {
			throw new ApiError(
				response.error?.message ?? 'Password change failed',
				0,
				response.error?.code ?? 'EXECUTION_ERROR',
			);
		}
	},
};

export default usersService;
