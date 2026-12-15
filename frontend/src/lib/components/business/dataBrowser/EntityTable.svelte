<script
	lang="ts"
	generics="T extends { id: string; properties: Record<string, unknown> }"
>
	import { t } from '$i18n';
	import type { LucideIcon } from '@lucide/svelte';
	import DataTable from '$components/common/DataTable.svelte';
	import ListToolbar from '$components/common/ListToolbar.svelte';
	import { formatCellValue } from '$utils/parseData';

	/** Extra entity columns rendered between the ID column and the properties. */
	interface Column {
		header: string;
		value: (row: T) => string | number;
		mono?: boolean;
	}

	let {
		filterOptions,
		filterLabel,
		selectedFilter,
		onFilterChange,
		loading,
		rows,
		columns,
		properties,
		total,
		page,
		pageSize,
		selectedIds,
		icon,
		emptyNoSelection,
		emptyFiltered,
		emptyHint,
		onToggleSelect,
		onViewDetail,
		onViewInGraph,
		onCopyId,
		onEdit,
		onDelete,
		onPageChange,
		onPageSizeChange,
	}: {
		filterOptions: string[];
		filterLabel: string;
		selectedFilter: string | null;
		onFilterChange: (e: Event) => void;
		loading: boolean;
		rows: T[];
		columns: Column[];
		properties: string[];
		total: number;
		page: number;
		pageSize: number;
		selectedIds: Set<string>;
		icon: LucideIcon;
		emptyNoSelection: string;
		emptyFiltered: string;
		emptyHint: string;
		onToggleSelect: (id: string) => void;
		onViewDetail: (row: T) => void;
		onViewInGraph: (row: T) => void;
		onCopyId: (row: T) => void;
		onEdit: (row: T) => void;
		onDelete: (row: T) => void;
		onPageChange: (page: number) => void;
		onPageSizeChange: (pageSize: number) => void;
	} = $props();

	const tableColumns = $derived([
		{ key: 'select', header: '' },
		{ key: 'id', header: 'ID', mono: true },
		...columns.map((column) => ({
			key: column.header,
			header: column.header,
			mono: column.mono,
		})),
		...properties.map((property) => ({
			key: `property:${property}`,
			header: property,
		})),
		{ key: 'actions', header: t('common.actions') },
	]);

	// Without a selected type the table has nothing to list, so the two empty
	// reasons stay distinct.
	const emptyMessage = $derived(selectedFilter ? emptyFiltered : emptyNoSelection);
	const emptyHintText = $derived(selectedFilter ? emptyHint : undefined);

	function extraValue(row: T, key: string): string | number {
		const column = columns.find((item) => item.header === key);
		return column ? column.value(row) : '';
	}
</script>

<ListToolbar>
	<select
		class="ui-input ui-input-sm"
		value={selectedFilter || ''}
		onchange={onFilterChange}
	>
		<option value="">-- {filterLabel} --</option>
		{#each filterOptions as option (option)}
			<option value={option}>{option}</option>
		{/each}
	</select>
</ListToolbar>

<DataTable
	columns={tableColumns}
	{rows}
	rowKey={(row) => row.id}
	loading={loading}
	total={total}
	{page}
	{pageSize}
	{icon}
	emptyMessage={emptyMessage}
	emptyHint={emptyHintText}
	{onPageChange}
	{onPageSizeChange}
>
	{#snippet cell(column, row)}
		{#if column.key === 'select'}
			<input
				type="checkbox"
				class="cursor-pointer"
				checked={selectedIds.has(String(row.id))}
				onchange={() => onToggleSelect(String(row.id))}
			/>
		{:else if column.key === 'id'}
			{row.id}
		{:else if column.key === 'actions'}
			<button class="ui-link text-xs" onclick={() => onViewDetail(row)}
				>{t('dataBrowser.viewDetail')}</button
			>
			<button
				class="ml-2 text-success hover:text-success text-xs cursor-pointer"
				onclick={() => onViewInGraph(row)}
				>{t('graphPreview.openInGraph')}</button
			>
			<button
				class="ml-2 text-muted hover:text-ink text-xs cursor-pointer"
				onclick={() => onCopyId(row)}>{t('dataBrowser.copyId')}</button
			>
			<button
				class="ml-2 text-warning hover:text-warning text-xs cursor-pointer"
				onclick={() => onEdit(row)}
				>{t('dataBrowser.editUpdate')}</button
			>
			<button
				class="ml-2 ui-link-danger text-xs"
				onclick={() => onDelete(row)}
				>{t('dataBrowser.editDelete')}</button
			>
		{:else if column.key.startsWith('property:')}
			<span class="block max-w-40 truncate"
				>{formatCellValue(row.properties[column.key.slice('property:'.length)])}</span
			>
		{:else}
			{extraValue(row, column.key)}
		{/if}
	{/snippet}
</DataTable>
