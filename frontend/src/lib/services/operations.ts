import { call, client } from '$lib/api/client';

export interface SavepointInfo {
	id: number;
	name: string | null;
	created_at: string;
}

export interface ActiveTransaction {
	transaction_id: number;
	state: string;
	owner: string;
	elapsed_ms: number;
	last_activity_ms: number;
	rollback_only: boolean;
	staged_bytes: number;
	undo_bytes: number;
	blocking_reason: unknown;
	read_timestamp: unknown;
	write_timestamp: unknown;
}

function toTransaction(row: Record<string, unknown>): ActiveTransaction {
	const num = (value: unknown): number =>
		typeof value === 'number' && Number.isFinite(value) ? value : 0;
	const str = (value: unknown): string =>
		typeof value === 'string' ? value : String(value ?? '');
	return {
		transaction_id: num(row.transaction_id),
		state: str(row.state),
		owner: str(row.owner),
		elapsed_ms: num(row.elapsed_ms),
		last_activity_ms: num(row.last_activity_ms),
		rollback_only: row.rollback_only === true,
		staged_bytes: num(row.staged_bytes),
		undo_bytes: num(row.undo_bytes),
		blocking_reason: row.blocking_reason ?? null,
		read_timestamp: row.read_timestamp ?? null,
		write_timestamp: row.write_timestamp ?? null,
	};
}

export const operationsService = {
	config: async (): Promise<unknown> => call(client.GET('/v1/config')),

	configKey: async (section: string, key: string): Promise<unknown> =>
		call(
			client.GET('/v1/config/{section}/{key}', {
				params: { path: { section, key } },
			}),
		),

	updateConfigKey: async (
		section: string,
		key: string,
		value: unknown,
	): Promise<unknown> =>
		call(
			client.PUT('/v1/config/{section}/{key}', {
				params: { path: { section, key } },
				body: { value: value as never },
			}),
		),

	resetConfigKey: async (section: string, key: string): Promise<unknown> =>
		call(
			client.DELETE('/v1/config/{section}/{key}', {
				params: { path: { section, key } },
			}),
		),

	transactions: async (): Promise<ActiveTransaction[]> => {
		const payload = await call<unknown>(client.GET('/v1/transactions'));
		if (!Array.isArray(payload)) return [];
		return payload
			.filter(
				(item): item is Record<string, unknown> =>
					typeof item === 'object' && item !== null,
			)
			.map(toTransaction);
	},

	beginTransaction: async (options?: {
		readOnly?: boolean;
		isolationLevel?: string;
	}): Promise<{ transaction_id: number; status: string }> =>
		call(
			client.POST('/v1/transactions', {
				body: {
					read_only: options?.readOnly === true,
					isolation_level: options?.isolationLevel ?? null,
				} as never,
			}),
		),

	commitTransaction: async (id: number): Promise<unknown> =>
		call(
			client.POST('/v1/transactions/{id}/commit', {
				params: { path: { id } },
			}),
		),

	rollbackTransaction: async (id: number): Promise<unknown> =>
		call(
			client.POST('/v1/transactions/{id}/rollback', {
				params: { path: { id } },
			}),
		),

	killTransaction: async (id: number): Promise<void> => {
		await call(
			client.POST('/v1/transactions/{id}/kill', {
				params: { path: { id } },
			}),
		);
	},

	retryTransactionOutbox: async (id: number): Promise<unknown> =>
		call(
			client.POST('/v1/transactions/{id}/outbox/retry', {
				params: { path: { id } },
			}),
		),

	savepoints: async (id: number): Promise<SavepointInfo[]> => {
		const payload = await call<unknown>(
			client.GET('/v1/transactions/{id}/savepoints', {
				params: { path: { id } },
			}),
		);
		if (!Array.isArray(payload)) return [];
		return payload
			.filter(
				(entry): entry is Record<string, unknown> =>
					typeof entry === 'object' && entry !== null,
			)
			.map((entry) => ({
				id: typeof entry.id === 'number' ? entry.id : 0,
				name: typeof entry.name === 'string' ? entry.name : null,
				created_at:
					typeof entry.created_at === 'string' ? entry.created_at : '',
			}));
	},

	createSavepoint: async (id: number, name?: string): Promise<unknown> =>
		call(
			client.POST('/v1/transactions/{id}/savepoints', {
				params: { path: { id } },
				body: { name: name ?? null } as never,
			}),
		),

	listSavepoints: async (id: number): Promise<unknown> =>
		call(
			client.GET('/v1/transactions/{id}/savepoints', {
				params: { path: { id } },
			}),
		),

	rollbackToSavepoint: async (id: number, sid: number): Promise<unknown> =>
		call(
			client.POST('/v1/transactions/{id}/savepoints/{sid}/rollback', {
				params: { path: { id, sid } },
			}),
		),

	releaseSavepoint: async (id: number, sid: number): Promise<unknown> =>
		call(
			client.DELETE('/v1/transactions/{id}/savepoints/{sid}', {
				params: { path: { id, sid } },
			}),
		),
};

export default operationsService;
