/**
 * Parser for the filter expression the data browser sends as the `filter`
 * query parameter (see `$utils/filterExpression`).
 *
 * The mock previously ignored the parameter, so filtering and the optimistic
 * edit conflict check (which narrows by `id`) both silently matched every row.
 * This module evaluates the same small predicate grammar the backend accepts:
 * `field == value AND field CONTAINS 'text'` with AND/OR joining.
 */

import { MockFailure } from './index';

export type RowPredicate = (values: Record<string, unknown>) => boolean;

const OPERATOR_PATTERN =
	/^([A-Za-z_][A-Za-z0-9_]*)\s*(==|!=|>=|<=|>|<|\bCONTAINS\b|\bSTARTS WITH\b|\bENDS WITH\b)\s*(.+)$/i;

interface Condition {
	field: string;
	operator: string;
	value: unknown;
}

/** Split on top-level AND/OR so quoted values may contain the same words. */
function splitTopLevel(
	text: string,
): { logic: 'AND' | 'OR'; parts: string[] } | null {
	const parts: string[] = [];
	let logic: 'AND' | 'OR' | null = null;
	let quote: string | null = null;
	let escaped = false;
	let current = '';
	for (let index = 0; index < text.length; index += 1) {
		const char = text[index];
		if (escaped) {
			current += char;
			escaped = false;
			continue;
		}
		if (char === '\\') {
			current += char;
			escaped = true;
			continue;
		}
		if (quote) {
			current += char;
			if (char === quote) quote = null;
			continue;
		}
		if (char === "'" || char === '"') {
			quote = char;
			current += char;
			continue;
		}
		const rest = text.slice(index);
		const joiner = /^(\s+)(AND|OR)(\s+)/i.exec(rest);
		if (joiner) {
			const found = joiner[2].toUpperCase() === 'OR' ? 'OR' : 'AND';
			if (logic !== null && logic !== found) return null;
			logic = found;
			parts.push(current.trim());
			current = '';
			index += joiner[0].length - 1;
			continue;
		}
		current += char;
	}
	parts.push(current.trim());
	if (parts.some((part) => part === '')) return null;
	return { logic: logic ?? 'AND', parts };
}

function parseValue(raw: string): unknown {
	const text = raw.trim();
	if (text.startsWith("'")) {
		if (!text.endsWith("'") || text.length < 2) return undefined;
		return text
			.slice(1, -1)
			.replace(/\\\\/g, '\\')
			.replace(/\\'/g, "'")
			.replace(/''/g, "'");
	}
	if (text.startsWith('"')) {
		if (!text.endsWith('"') || text.length < 2) return undefined;
		return text.slice(1, -1).replace(/\\\\/g, '\\').replace(/\\"/g, '"');
	}
	const lowered = text.toLowerCase();
	if (lowered === 'true') return true;
	if (lowered === 'false') return false;
	if (lowered === 'null') return null;
	const numeric = Number(text);
	if (text !== '' && Number.isFinite(numeric)) return numeric;
	return text;
}

function parseCondition(part: string): Condition | null {
	const match = OPERATOR_PATTERN.exec(part);
	if (!match) return null;
	const value = parseValue(match[3]);
	if (value === undefined) return null;
	return {
		field: match[1],
		operator: match[2].toUpperCase().replace(/\s+/g, ' '),
		value,
	};
}

function asNumber(value: unknown): number | null {
	if (typeof value === 'number' && Number.isFinite(value)) return value;
	if (typeof value === 'string' && value.trim() !== '') {
		const parsed = Number(value);
		if (Number.isFinite(parsed)) return parsed;
	}
	return null;
}

function compare(left: unknown, right: unknown): number | null {
	const leftNumber = asNumber(left);
	const rightNumber = asNumber(right);
	if (leftNumber !== null && rightNumber !== null) {
		return leftNumber === rightNumber ? 0 : leftNumber < rightNumber ? -1 : 1;
	}
	if (typeof left === 'string' && typeof right === 'string') {
		return left === right ? 0 : left < right ? -1 : 1;
	}
	if (typeof left === 'boolean' && typeof right === 'boolean') {
		return left === right ? 0 : 1;
	}
	return null;
}

function matches(
	condition: Condition,
	values: Record<string, unknown>,
): boolean {
	const actual = values[condition.field];
	switch (condition.operator) {
		case '==':
			return compare(actual, condition.value) === 0;
		case '!=':
			return compare(actual, condition.value) !== 0;
		case '>': {
			const result = compare(actual, condition.value);
			return result !== null && result > 0;
		}
		case '<': {
			const result = compare(actual, condition.value);
			return result !== null && result < 0;
		}
		case '>=': {
			const result = compare(actual, condition.value);
			return result !== null && result >= 0;
		}
		case '<=': {
			const result = compare(actual, condition.value);
			return result !== null && result <= 0;
		}
		case 'CONTAINS':
			return (
				typeof actual === 'string' &&
				actual.toLowerCase().includes(String(condition.value).toLowerCase())
			);
		case 'STARTS WITH':
			return (
				typeof actual === 'string' &&
				actual.toLowerCase().startsWith(String(condition.value).toLowerCase())
			);
		case 'ENDS WITH':
			return (
				typeof actual === 'string' &&
				actual.toLowerCase().endsWith(String(condition.value).toLowerCase())
			);
		default:
			return false;
	}
}

/** Compile a filter expression into a predicate; unknown syntax is rejected. */
export function compilePredicate(
	filter: string | null | undefined,
): RowPredicate {
	if (!filter || !filter.trim()) return () => true;
	const split = splitTopLevel(filter);
	if (!split) {
		throw new MockFailure(
			400,
			'INVALID_FILTER',
			`Cannot parse filter expression: ${filter}`,
		);
	}
	const conditions: Condition[] = [];
	for (const part of split.parts) {
		const condition = parseCondition(part);
		if (!condition) {
			throw new MockFailure(
				400,
				'INVALID_FILTER',
				`Cannot parse filter condition: ${part}`,
			);
		}
		conditions.push(condition);
	}
	const logic = split.logic;
	return (values) =>
		logic === 'AND'
			? conditions.every((condition) => matches(condition, values))
			: conditions.some((condition) => matches(condition, values));
}
