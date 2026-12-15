<script lang="ts">
	import { t } from '$i18n';

	/**
	 * Page footer for both pagination tracks: a known `total` renders the
	 * total, the last page and a bounded next button, while an unknown total
	 * falls back to `hasMore` supplied by the caller.
	 */
	let {
		page,
		pageSize,
		total = null,
		hasMore = false,
		onPageChange,
		onPageSizeChange,
		pageSizeOptions = [20, 50, 100],
	}: {
		page: number;
		pageSize: number;
		total?: number | null;
		hasMore?: boolean;
		onPageChange: (page: number) => void;
		onPageSizeChange?: (pageSize: number) => void;
		pageSizeOptions?: number[];
	} = $props();

	const lastPage = $derived(
		total === null ? null : Math.max(1, Math.ceil(total / pageSize)),
	);
	const nextDisabled = $derived(
		lastPage === null ? !hasMore : page >= lastPage,
	);
</script>

<div
	class="flex flex-wrap items-center justify-between gap-2 mt-4 text-sm text-muted"
>
	<span>
		{#if total !== null}{t('common.paginationTotal', { total })}{/if}
	</span>
	<div class="flex flex-wrap items-center gap-2">
		{#if onPageSizeChange}
			<label class="flex items-center gap-1 text-xs text-muted">
				{t('common.pageSize')}
				<select
					class="ui-input ui-input-xs"
					value={pageSize}
					onchange={(event) =>
						onPageSizeChange?.(Number(event.currentTarget.value))}
				>
					{#each pageSizeOptions as size (size)}
						<option value={size}>{size}</option>
					{/each}
				</select>
			</label>
		{/if}
		<button
			class="ui-btn ui-btn-ghost ui-btn-sm"
			disabled={page <= 1}
			onclick={() => onPageChange(page - 1)}>{t('common.prev')}</button
		>
		<span class="px-2">
			{t('common.page')}
			{page}
			{#if lastPage !== null}/ {lastPage}{/if}
		</span>
		<button
			class="ui-btn ui-btn-ghost ui-btn-sm"
			disabled={nextDisabled}
			onclick={() => onPageChange(page + 1)}>{t('common.next')}</button
		>
	</div>
</div>
