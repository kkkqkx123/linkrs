/**
 * Typed API client built on openapi-fetch.
 * Paths, methods, params and bodies are checked against the generated
 * OpenAPI contract (schema.d.ts).
 *
 * Preview-mode implementation: serves every request from the in-repo mock
 * backend (`$lib/mock`). Selected by Vite alias in preview mode. Error
 * normalization and session handling are shared with the real client.
 */

import type { Client } from 'openapi-fetch';
import type { paths } from './schema';
import { API_BASE_URL } from '$app/env/public';
import { rawFetchWithAuth } from './errors';
import {
	MockFailure,
	failureBody,
	register,
	routeMock,
	type MockContext,
} from '$lib/mock/index';
import { mockRawFetch } from '$lib/mock/http';
import { connectionHandlers } from '$lib/mock/handlers/connection';
import { dataBrowserHandlers } from '$lib/mock/handlers/dataBrowser';
import { graphHandlers } from '$lib/mock/handlers/graph';
import { managementHandlers } from '$lib/mock/handlers/management';
import { monitoringHandlers } from '$lib/mock/handlers/monitoring';
import { queryHandlers } from '$lib/mock/handlers/query';
import { schemaHandlers } from '$lib/mock/handlers/schema';
import { usersHandlers } from '$lib/mock/handlers/users';

export * from './errors';

export const BASE_URL = API_BASE_URL;

/** Mock-mode failure result shaped like an openapi-fetch response. */
function mockFailureResult(failure: MockFailure): {
	data?: undefined;
	error: unknown;
	response: Response;
} {
	return {
		error: failureBody(failure.code, failure.message),
		response: new Response(
			JSON.stringify(failureBody(failure.code, failure.message)),
			{
				status: failure.status,
			},
		),
	};
}

/** Extract `{ path, query, body }` from an openapi-fetch options object. */
function mockContext(options?: {
	params?: { path?: Record<string, string>; query?: Record<string, unknown> };
	body?: unknown;
}): MockContext {
	return {
		path: options?.params?.path ?? {},
		query: (options?.params?.query ?? {}) as MockContext['query'],
		body: options?.body,
	};
}

type MockMethod = 'GET' | 'POST' | 'PUT' | 'DELETE' | 'PATCH';

function mockMethod(
	method: MockMethod,
	pathTemplate: string,
	options?: Parameters<typeof mockContext>[0],
) {
	const promise = routeMock(method, pathTemplate, mockContext(options))
		.then((result) => ({
			data: result.payload,
			error: undefined,
			response: new Response(JSON.stringify(result.payload), {
				status: result.status,
			}),
		}))
		.catch((failure: unknown) =>
			failure instanceof MockFailure
				? mockFailureResult(failure)
				: mockFailureResult(
						new MockFailure(500, 'MOCK_ERROR', String(failure)),
					),
		);
	return promise as Promise<{
		data?: unknown;
		error?: unknown;
		response: Response;
	}>;
}

/**
 * Mock proxy exposing the same method surface as the openapi-fetch client.
 * Dispatch is keyed on the exact path template literal the callers pass, so no
 * URL parsing is needed.
 */
const mockClient = {
	GET: (path: string, options?: Parameters<typeof mockContext>[0]) =>
		mockMethod('GET', path, options),
	POST: (path: string, options?: Parameters<typeof mockContext>[0]) =>
		mockMethod('POST', path, options),
	PUT: (path: string, options?: Parameters<typeof mockContext>[0]) =>
		mockMethod('PUT', path, options),
	DELETE: (path: string, options?: Parameters<typeof mockContext>[0]) =>
		mockMethod('DELETE', path, options),
	PATCH: (path: string, options?: Parameters<typeof mockContext>[0]) =>
		mockMethod('PATCH', path, options),
};

// Register all domain handlers once, at module load.
register({
	...connectionHandlers,
	...schemaHandlers,
	...graphHandlers,
	...queryHandlers,
	...dataBrowserHandlers,
	...monitoringHandlers,
	...managementHandlers,
	...usersHandlers,
});

export const client = mockClient as unknown as Client<paths>;

/**
 * Raw transport for SSE streams, multipart upload and file download. Served by
 * the mock layer, but callers run the same frame parsers and error handling as
 * against a real backend.
 */
export function rawFetch(
	path: string,
	init?: RequestInit,
): Promise<Response> {
	return rawFetchWithAuth(path, init, (input, opts) =>
		mockRawFetch(String(input), opts),
	);
}
