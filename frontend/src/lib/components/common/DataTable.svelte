<script lang="ts" generics="T">
	import type { Snippet } from 'svelte';
	import { ChevronDown, ChevronsUpDown, ChevronUp, type LucideIcon } from '@lucide/svelte';
	import ListState from '$components/common/ListState.svelte';
	import Pagination from '$components/common/Pagination.svelte';
	import { formatCellValue } from '$utils/parseData';
	import { toggleSort, type SortState } from '$utils/tableSort';

	/** One table column; `key` is both the row field and the snippet switch. */
	interface Column {
		key: string;
		header: string;
		mono?: boolean;
		class?: string;
		sortable?: boolean;
	}

	/**
	 * Static list table: scrolling frame, three states and an optional page
	 * footer. Streaming result tables stay on `VirtualTable`, which owns
	 * appended rows and frozen column widths.
	 *
	 * One page of rows is the unit here: callers paginate (server or client)
	 * above this component, so a render above `MAX_ROWS` means the page window
	 * was skipped. Result sets that genuinely exceed one page belong in
	 * `VirtualTable` instead of a half-virtualized table.
	 */
	const MAX_ROWS = 200;
	let {
		columns,
		rows,
		rowKey,
		cell,
		header,
		rowClass,
		/* Opt this one table into the dense density without changing the page. */
		dense = false,
		loading = false,
		error = null,
		emptyMessage,
		emptyHint,
		icon,
		class: klass = '',
		page,
		pageSize,
		total = null,
		hasMore = false,
		onPageChange,
		onPageSizeChange,
		pageSizeOptions,
		sort = null,
		onSortChange,
	}: {
		columns: Column[];
		rows: T[];
		rowKey: (row: T) => string | number;
		cell?: Snippet<[Column, T]>;
		header?: Snippet<[Column]>;
		rowClass?: (row: T) => string;
		dense?: boolean;
		loading?: boolean;
		error?: string | null;
		emptyMessage: string;
		emptyHint?: string;
		icon?: LucideIcon;
		class?: string;
		page?: number;
		pageSize?: number;
		total?: number | null;
		hasMore?: boolean;
		onPageChange?: (page: number) => void;
		onPageSizeChange?: (pageSize: number) => void;
		pageSizeOptions?: number[];
		sort?: SortState | null;
		onSortChange?: (sort: SortState) => void;
	} = $props();

	function valueOf(row: T, key: string): string {
		return formatCellValue((row as unknown as Record<string, unknown>)[key]);
	}

	$effect(() => {
		if (import.meta.env.DEV && rows.length > MAX_ROWS) {
			console.warn(
				`DataTable received ${rows.length} rows; paginate above ${MAX_ROWS} and keep large result sets on VirtualTable.`,
			);
		}
	});
</script>

<ListState
	{loading}
	{error}
	empty={rows.length === 0}
	{emptyMessage}
	{emptyHint}
	{icon}
>
	<div
		class="ui-table-frame {klass}"
		data-density={dense ? 'dense' : undefined}
	>
		<table class="ui-table w-full">
			<thead>
				<tr>
					{#each columns as column (column.key)}
						<th
							aria-sort={sort && sort.key === column.key
								? sort.direction === 'asc'
									? 'ascending'
									: 'descending'
								: undefined}
						>
							{#if column.sortable && onSortChange}
								<button
									type="button"
									class="ui-table-sort"
									onclick={() => onSortChange(toggleSort(sort, column.key))}
								>
									{#if header}{@render header(column)}{:else}{column.header}{/if}
									{#if sort && sort.key === column.key}
										{#if sort.direction === 'asc'}
											<ChevronUp size={14} />
										{:else}
											<ChevronDown size={14} />
										{/if}
									{:else}
										<ChevronsUpDown size={14} />
									{/if}
								</button>
							{:else if header}
								{@render header(column)}
							{:else}
								{column.header}
							{/if}
						</th>
					{/each}
				</tr>
			</thead>
			<tbody>
				{#each rows as row (rowKey(row))}
					<tr class={rowClass ? rowClass(row) : ''}>
						{#each columns as column (column.key)}
							<td class="{column.mono ? 'font-mono' : ''} {column.class ?? ''}">
								{#if cell}{@render cell(column, row)}{:else}{valueOf(
										row,
										column.key,
									)}{/if}
							</td>
						{/each}
					</tr>
				{/each}
			</tbody>
		</table>
	</div>
	{#if page !== undefined && pageSize !== undefined && onPageChange}
		<Pagination
			{page}
			{pageSize}
			{total}
			{hasMore}
			{onPageChange}
			{onPageSizeChange}
			{pageSizeOptions}
		/>
	{/if}
</ListState>
