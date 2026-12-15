import { call, client } from '$lib/api/client';
import type { components } from '$lib/api/schema';
import { asArray, isRecord } from '$utils/parse';

type LoginRequest = components['schemas']['LoginRequest'];
type LoginResponse = components['schemas']['LoginResponse'];
type CreateSessionRequest = components['schemas']['CreateSessionRequest'];
type SessionResponse = components['schemas']['SessionResponse'];

/** Health payload; the contract leaves it untyped so the view narrows it. */
export interface HealthResponse {
	status?: string;
	version?: string;
	uptime?: number;
	[key: string]: unknown;
}

export interface LoginParams {
	username: string;
	password: string;
}

export interface CreateSessionParams {
	username: string;
	clientIp: string;
}

/** Current user payload; extra role fields stay optional until backends adopt them. */
export interface AuthMeResponse {
	username: string;
	role?: string | null;
	display_role?: string | null;
	roles?: Array<string | { role?: string }> | null;
	space_roles?: Record<string, string> | null;
	[key: string]: unknown;
}

/** Session detail; the contract leaves it untyped so the view narrows it. */
export interface SessionDetail {
	session_id: number;
	username: string;
	space_name?: string;
	graph_addr?: string;
	timezone?: string;
}

function asSessionDetail(value: unknown): SessionDetail {
	const record = isRecord(value) ? value : {};
	return {
		session_id: typeof record.session_id === 'number' ? record.session_id : 0,
		username: typeof record.username === 'string' ? record.username : '',
		space_name:
			typeof record.space_name === 'string' ? record.space_name : undefined,
		graph_addr:
			typeof record.graph_addr === 'string' ? record.graph_addr : undefined,
		timezone: typeof record.timezone === 'string' ? record.timezone : undefined,
	};
}

export interface SessionListItem {
	session_id: number;
	username: string;
	space_name?: string;
	graph_addr?: string;
	active_queries?: number;
}

export interface SessionListParams {
	page: number;
	pageSize: number;
	q?: string;
}

export interface SessionListResult {
	sessions: SessionListItem[];
	/** Rows matching the filters, independent of the page window. */
	total: number;
	serverPaged: boolean;
}

function asSessionList(value: unknown): SessionListResult {
	const record = isRecord(value) ? value : {};
	const raw = Array.isArray(record.sessions) ? record.sessions : [];
	const sessions = asArray(raw).map((entry) => ({
		session_id: typeof entry.session_id === 'number' ? entry.session_id : 0,
		username: typeof entry.username === 'string' ? entry.username : '',
		space_name:
			typeof entry.space_name === 'string' ? entry.space_name : undefined,
		graph_addr:
			typeof entry.graph_addr === 'string' ? entry.graph_addr : undefined,
		active_queries:
			typeof entry.active_queries === 'number' ? entry.active_queries : undefined,
	}));
	return {
		sessions,
		total:
			typeof record.total === 'number' && Number.isFinite(record.total)
				? record.total
				: sessions.length,
		serverPaged: true,
	};
}

export const connectionService = {
	login: async (params: LoginParams): Promise<LoginResponse> =>
		call(client.POST('/v1/auth/login', { body: params as LoginRequest })),

	logout: async (): Promise<void> => {
		await call<unknown>(client.POST('/v1/auth/logout'));
	},

	health: async (): Promise<HealthResponse> => call(client.GET('/v1/health')),

	me: async (): Promise<AuthMeResponse> =>
		call(client.GET('/v1/auth/me')),

	sessions: {
		create: async (params: CreateSessionParams): Promise<SessionResponse> =>
			call(
				client.POST('/v1/sessions', {
					body: {
						username: params.username,
						client_ip: params.clientIp,
					} as CreateSessionRequest,
				}),
			),
		list: async (params: SessionListParams): Promise<SessionListResult> =>
			asSessionList(
				await call<unknown>(
					client.GET('/v1/sessions', {
						params: {
							query: {
								limit: params.pageSize,
								offset: (params.page - 1) * params.pageSize,
								q: params.q || undefined,
							},
						},
					}),
				),
			),
		get: async (id: number): Promise<SessionDetail> =>
			asSessionDetail(
				await call<unknown>(
					client.GET('/v1/sessions/{id}', { params: { path: { id } } }),
				),
			),
		delete: async (id: number): Promise<void> => {
			await call<unknown>(
				client.DELETE('/v1/sessions/{id}', { params: { path: { id } } }),
			);
		},

		listVariables: async (id: number): Promise<unknown> =>
			call(
				client.GET('/v1/sessions/{id}/variables', {
					params: { path: { id } },
				}),
			),

		setVariable: async (
			id: number,
			name: string,
			value: unknown,
		): Promise<unknown> =>
			call(
				client.POST('/v1/sessions/{id}/variables', {
					params: { path: { id } },
					body: { name, value } as never,
				}),
			),

		deleteVariable: async (id: number, name: string): Promise<unknown> =>
			call(
				client.DELETE('/v1/sessions/{id}/variables/{name}', {
					params: { path: { id, name } },
				}),
			),
	},
};

export default connectionService;
