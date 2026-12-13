/**
 * Mock scenario switches, read from URL query params
 * (`?scenario=slow|error|empty&fail=query,transaction`) or localStorage
 * (`mockScenario`, `mockFaults`, `mockLatencyMs`).
 *
 * The global `error` scenario fails every request, which is too coarse to
 * debug a single panel. `fail` injects a failure for one domain only.
 */

export type Scenario = 'normal' | 'slow' | 'error' | 'empty';

export type FaultDomain =
	| 'schema'
	| 'data'
	| 'query'
	| 'transaction'
	| 'monitoring'
	| 'transfer'
	| 'stream';

export interface DomainFault {
	status: number;
	code: string;
	message: string;
}

function readParam(name: string): string | null {
	try {
		const value = new URLSearchParams(window.location.search).get(name);
		if (value) return value;
		return localStorage.getItem(name);
	} catch {
		return null;
	}
}

export function currentScenario(): Scenario {
	const value = readParam('scenario');
	const scenario: Scenario =
		value === 'slow' || value === 'error' || value === 'empty'
			? value
			: 'normal';
	return scenario;
}

/** Simulated network latency, inflated under the `slow` scenario. */
export function mockDelay(baseMs = 120): Promise<void> {
	const override = Number(readParam('latency'));
	const configured =
		Number.isFinite(override) && override > 0 ? override : baseMs;
	const ms =
		currentScenario() === 'slow' ? Math.max(configured, 1500) : configured;
	return new Promise((resolve) => setTimeout(resolve, ms));
}

/** True when the `error` scenario is active and every call should fail. */
export function scenarioWantsError(): boolean {
	return currentScenario() === 'error';
}

/** True when the `empty` scenario is active: collections render empty. */
export function scenarioIsEmpty(): boolean {
	return currentScenario() === 'empty';
}

/**
 * Domain-scoped failure injection. Handlers ask for their own domain so a
 * panel can be exercised against a failing backend without breaking the rest
 * of the app.
 */
export function faultFor(domain: FaultDomain): DomainFault | null {
	const configured = readParam('fail');
	if (!configured) return null;
	const domains = configured
		.split(',')
		.map((entry) => entry.trim().toLowerCase())
		.filter(Boolean);
	if (!domains.includes(domain)) return null;
	return {
		status: 503,
		code: 'BACKEND_UNAVAILABLE',
		message: `Mock fault injection is active for ${domain}`,
	};
}
