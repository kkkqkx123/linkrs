<script lang="ts">
	import { t } from '$i18n';
	import EmptyState from '$components/common/EmptyState.svelte';
	import StructuredPayload from '$components/common/StructuredPayload.svelte';
	import SpaceIdSelect from '$components/business/retrieval/SpaceIdSelect.svelte';
	import { queryService } from '$services/query';
	import { vectorService } from '$services/vector';
	import { formatScore } from '$utils/metricsFormat';
	import { retrievalHitId } from '$utils/dataBrowserTab';
	import { describeError, reportError } from '$utils/errorReport';

	let {
		currentSpace,
		onViewInGraph,
	}: {
		currentSpace: string | null;
		onViewInGraph?: (row: Record<string, unknown>) => void;
	} = $props();

	let indexName = $state('');
	let mode = $state<'vector' | 'text'>('vector');
	let vectorText = $state('');
	let queryText = $state('');
	let limit = $state(10);

	// Retrieval results render in one static table, so the request itself is
	// bounded instead of the result being truncated after the fact.
	const MAX_LIMIT = 200;

	function clampLimit(): number {
		const numeric = Number(limit);
		const bounded = Number.isFinite(numeric) ? Math.floor(numeric) : 10;
		limit = Math.min(MAX_LIMIT, Math.max(1, bounded));
		return limit;
	}

	let loading = $state(false);
	let error = $state<string | null>(null);
	let columns = $state<string[]>([]);
	let rows = $state<Record<string, unknown>[]>([]);
	let searched = $state(false);

	// Index management (migrated from the legacy /vector page).
	let spaceId = $state(1);
	let tagName = $state('');
	let fieldName = $state('');
	let vectorSize = $state(128);
	let distance = $state('Cosine');
	let rebuildId = $state('');
	let manageLoading = $state(false);
	let manageError = $state<string | null>(null);
	let managePayload = $state<unknown>(null);

	// Point-level operations over the selected index.
	let pointId = $state('');
	let pointIdsText = $state('');
	let scrollLimit = $state(10);
	let scrollOffset = $state('');
	let payloadText = $state('{}');
	let payloadKeysText = $state('');

	function splitList(raw: string): string[] {
		return raw
			.split(/[\s,]+/)
			.map((item) => item.trim())
			.filter(Boolean);
	}

	function parsePayloadObject(): Record<string, unknown> | null {
		try {
			const parsed = JSON.parse(payloadText);
			if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed))
				return null;
			return parsed as Record<string, unknown>;
		} catch {
			return null;
		}
	}

	function requirePayload(): Record<string, unknown> | null {
		const payload = parsePayloadObject();
		if (!payload) {
			manageError = t('vector.invalidPayload');
			return null;
		}
		return payload;
	}

	/** Column holding the similarity value, if the backend reports one. */
	const scoreColumn = $derived(
		columns.find((col) => /score|similarity|distance/i.test(col)) ?? null,
	);

	async function runManage(fn: () => Promise<unknown>) {
		manageLoading = true;
		manageError = null;
		managePayload = null;
		try {
			managePayload = await fn();
		} catch (err) {
			manageError = describeError(err) ?? t('notification.requestFailed');
			reportError(err);
		} finally {
			manageLoading = false;
		}
	}

	function parseVector(raw: string): number[] | null {
		const values = raw
			.split(/[\s,]+/)
			.map((s) => s.trim())
			.filter(Boolean)
			.map(Number);
		if (values.length === 0 || values.some((n) => !Number.isFinite(n)))
			return null;
		return values;
	}

	function quoteLiteral(raw: string): string {
		return `'${raw.replace(/'/g, "''")}'`;
	}

	async function runSearch() {
		error = null;
		if (!currentSpace) return;
		if (!indexName.trim()) return;
		let statement: string;
		if (mode === 'vector') {
			const vector = parseVector(vectorText);
			if (!vector) {
				error = t('dataBrowser.retrieval.invalidVector');
				return;
			}
			statement = `SEARCH VECTOR ${indexName.trim()} WITH vector=[${vector.join(', ')}] LIMIT ${clampLimit()}`;
		} else {
			if (!queryText.trim()) return;
			statement = `SEARCH VECTOR ${indexName.trim()} WITH text=${quoteLiteral(queryText.trim())} LIMIT ${clampLimit()}`;
		}
		loading = true;
		searched = true;
		try {
			const outcome = await queryService.execute({ query: statement });
			if (!outcome.success) {
				error = outcome.error?.message ?? t('errors.executeQuery');
				columns = [];
				rows = [];
				return;
			}
			columns = outcome.data?.columns ?? [];
			rows = (outcome.data?.rows ?? []) as Record<string, unknown>[];
		} catch (err) {
			error = describeError(err) ?? t('errors.executeQuery');
			reportError(err);
			columns = [];
			rows = [];
		} finally {
			loading = false;
		}
	}
</script>

<div class="space-y-4">
	<p class="text-xs text-muted">
		{t('dataBrowser.retrieval.runHintVector')}
	</p>

	<div class="grid md:grid-cols-3 gap-2 text-sm">
		<label class="ui-field">
			{t('dataBrowser.retrieval.indexName')}
			<input
				class="ui-input ui-input-sm font-mono"
				bind:value={indexName}
				placeholder="idx_doc_embedding"
			/>
		</label>
		<label class="ui-field">
			{t('dataBrowser.retrieval.limit')}
			<input
				type="number"
				min="1"
				max={MAX_LIMIT}
				class="ui-input ui-input-sm font-mono"
				bind:value={limit}
				onchange={clampLimit}
			/>
		</label>
		<div class="ui-field">
			<span class="text-xs text-muted">{t('dataBrowser.retrieval.mode')}</span>
			<div class="flex gap-2">
				<button
					class="ui-chip {mode === 'vector' ? 'ui-chip-active' : ''}"
					aria-pressed={mode === 'vector'}
					onclick={() => (mode = 'vector')}
				>
					{t('dataBrowser.retrieval.modeVector')}
				</button>
				<button
					class="ui-chip {mode === 'text' ? 'ui-chip-active' : ''}"
					aria-pressed={mode === 'text'}
					onclick={() => (mode = 'text')}
				>
					{t('dataBrowser.retrieval.modeText')}
				</button>
			</div>
		</div>
	</div>

	{#if mode === 'vector'}
		<label class="ui-field text-sm">
			{t('dataBrowser.retrieval.queryVector')}
			<input
				class="ui-input ui-input-sm font-mono"
				placeholder="0.1, 0.2, 0.3"
				bind:value={vectorText}
			/>
		</label>
	{:else}
		<label class="ui-field text-sm">
			{t('dataBrowser.retrieval.queryText')}
			<input
				class="ui-input ui-input-sm"
				bind:value={queryText}
				placeholder={t('dataBrowser.retrieval.queryText')}
			/>
		</label>
	{/if}

	<div>
		<button
			class="ui-btn ui-btn-primary ui-btn-sm"
			onclick={runSearch}
			disabled={loading || !currentSpace || !indexName.trim()}
		>
			{loading ? t('common.loading') : t('common.search')}
		</button>
	</div>

	{#if error}
		<div class="ui-alert ui-alert-error text-sm">{error}</div>
	{/if}

	{#if searched && !loading && !error}
		{#if rows.length > 0}
			<div class="ui-table-frame">
				<table class="ui-table w-full">
					<thead>
						<tr>
							{#each columns as col (col)}
								<th>{col}</th>
							{/each}
							<th>{t('common.actions')}</th>
						</tr>
					</thead>
					<tbody>
						{#each rows as row, i (i)}
							<tr class={i === 0 ? 'bg-primary-light' : ''}>
								{#each columns as col (col)}
									<td class="max-w-60 truncate font-mono text-xs">
										{col === scoreColumn
											? formatScore(row[col])
											: String(row[col] ?? '')}
									</td>
									<td>
										{#if onViewInGraph && retrievalHitId(row)}
											<button
												type="button"
												class="ui-btn ui-btn-ghost ui-btn-xs"
												onclick={() => onViewInGraph?.(row)}
											>
												{t('dataBrowser.retrieval.viewInGraph')}
											</button>
										{/if}
									</td>
								{/each}
							</tr>
						{/each}
					</tbody>
				</table>
			</div>
		{:else}
			<EmptyState message={t('dataBrowser.retrieval.noResults')} />
		{/if}
	{/if}

	<!-- Migrated index management -->
	<section class="ui-card p-4 mt-4">
		<h2 class="ui-section-title mb-3">{t('vector.manage')}</h2>
		<div class="ui-toolbar">
			<button
				class="ui-btn ui-btn-primary ui-btn-sm"
				onclick={() => runManage(() => vectorService.list())}
				disabled={manageLoading}
			>
				{manageLoading ? t('common.loading') : t('vector.list')}
			</button>
		</div>
		<div class="grid grid-cols-2 md:grid-cols-4 gap-2 text-sm mb-3">
			<div class="ui-field">
				<span class="text-xs text-muted">{t('vector.spaceId')}</span>
				<SpaceIdSelect bind:spaceId {currentSpace} />
			</div>
			<label class="ui-field">
				{t('vector.tag')}
				<input class="ui-input ui-input-sm font-mono" bind:value={tagName} />
			</label>
			<label class="ui-field">
				{t('vector.field')}
				<input class="ui-input ui-input-sm font-mono" bind:value={fieldName} />
			</label>
			<label class="ui-field">
				{t('vector.size')}
				<input
					type="number"
					class="ui-input ui-input-sm font-mono"
					bind:value={vectorSize}
				/>
			</label>
		</div>
		<div class="grid md:grid-cols-2 gap-2 text-sm mb-3">
			<label class="ui-field">
				{t('vector.distance')}
				<select class="ui-input ui-input-sm" bind:value={distance}>
					<option value="Cosine">Cosine</option>
					<option value="Euclidean">Euclidean</option>
					<option value="DotProduct">DotProduct</option>
				</select>
			</label>
			<label class="ui-field">
				{t('vector.rebuildId')}
				<input class="ui-input ui-input-sm font-mono" bind:value={rebuildId} />
			</label>
		</div>
		<div class="flex flex-wrap gap-2">
			<button
				class="ui-btn ui-btn-primary ui-btn-sm"
				onclick={() =>
					runManage(() =>
						vectorService.create({
							space_id: spaceId,
							tag_name: tagName,
							field_name: fieldName,
							vector_size: vectorSize,
							distance,
						}),
					)}
				disabled={manageLoading}
			>
				{t('common.create')}
			</button>
			<button
				class="ui-btn ui-btn-ghost ui-btn-sm"
				onclick={() =>
					runManage(() => vectorService.info(spaceId, tagName, fieldName))}
				disabled={manageLoading}
			>
				{t('common.detail')}
			</button>
			<button
				class="ui-btn ui-btn-danger ui-btn-sm"
				onclick={() =>
					runManage(() => vectorService.drop(spaceId, tagName, fieldName))}
				disabled={manageLoading}
			>
				{t('common.delete')}
			</button>
			<button
				class="ui-btn ui-btn-warn ui-btn-xs"
				onclick={() =>
					runManage(() =>
						vectorService.rebuild({
							space_id: spaceId,
							tag_name: tagName,
							field_name: fieldName,
						}),
					)}
				disabled={manageLoading}
			>
				{t('schema.rebuild')}
			</button>
			<button
				class="ui-btn ui-btn-soft ui-btn-xs"
				onclick={() =>
					runManage(() =>
						vectorService.clear({
							space_id: spaceId,
							tag_name: tagName,
							field_name: fieldName,
						}),
					)}
				disabled={manageLoading}
			>
				{t('common.clear')}
			</button>
			<button
				class="ui-btn ui-btn-ghost ui-btn-sm"
				onclick={() => runManage(() => vectorService.rebuildStatus(rebuildId))}
				disabled={manageLoading || !rebuildId}
			>
				{t('vector.rebuildStatus')}
			</button>
		</div>
		{#if manageError}
			<p class="ui-error-text mt-2">{manageError}</p>
		{/if}
		{#if managePayload !== null}
			<div class="mt-3">
				<StructuredPayload payload={managePayload} />
			</div>
		{/if}
	</section>

	<section class="ui-card p-4 mt-4">
		<h2 class="ui-section-title mb-3">{t('vector.pointOps')}</h2>
		<div class="grid grid-cols-2 md:grid-cols-4 gap-2 text-sm mb-3">
			<label class="ui-field">
				{t('vector.pointId')}
				<input class="ui-input ui-input-sm font-mono" bind:value={pointId} />
			</label>
			<label class="ui-field">
				{t('vector.pointIds')}
				<input class="ui-input ui-input-sm font-mono" bind:value={pointIdsText} />
			</label>
			<label class="ui-field">
				{t('vector.scrollLimit')}
				<input
					type="number"
					min="1"
					class="ui-input ui-input-sm font-mono"
					bind:value={scrollLimit}
				/>
			</label>
			<label class="ui-field">
				{t('vector.scrollOffset')}
				<input class="ui-input ui-input-sm font-mono" bind:value={scrollOffset} />
			</label>
		</div>
		<div class="grid md:grid-cols-2 gap-2 text-sm mb-3">
			<label class="ui-field">
				{t('vector.payload')}
				<textarea class="ui-input ui-input-sm font-mono" rows="3" bind:value={payloadText}></textarea>
			</label>
			<label class="ui-field">
				{t('vector.payloadKeys')}
				<input class="ui-input ui-input-sm font-mono" bind:value={payloadKeysText} />
			</label>
		</div>
		<div class="flex flex-wrap gap-2">
			<button
				class="ui-btn ui-btn-primary ui-btn-sm"
				onclick={() =>
					runManage(() =>
						vectorService.getPoint(spaceId, tagName, fieldName, pointId.trim()),
					)}
				disabled={manageLoading || !pointId.trim()}
			>
				{t('vector.getPoint')}
			</button>
			<button
				class="ui-btn ui-btn-soft ui-btn-sm"
				onclick={() =>
					runManage(() =>
						vectorService.scroll({
							space_id: spaceId,
							tag_name: tagName,
							field_name: fieldName,
							limit: scrollLimit,
							offset: scrollOffset.trim() || undefined,
						}),
					)}
				disabled={manageLoading}
			>
				{t('vector.scroll')}
			</button>
			<button
				class="ui-btn ui-btn-ghost ui-btn-sm"
				onclick={() =>
					runManage(() =>
						vectorService.count(spaceId, tagName, fieldName),
					)}
				disabled={manageLoading}
			>
				{t('vector.count')}
			</button>
			<button
				class="ui-btn ui-btn-primary ui-btn-sm"
				onclick={() => {
					const payload = requirePayload();
					if (!payload) return;
					void runManage(() =>
						vectorService.setPayload({
							space_id: spaceId,
							tag_name: tagName,
							field_name: fieldName,
							point_ids: splitList(pointIdsText),
							payload,
						}),
					);
				}}
				disabled={manageLoading || !pointIdsText.trim()}
			>
				{t('vector.setPayload')}
			</button>
			<button
				class="ui-btn ui-btn-soft ui-btn-sm"
				onclick={() => {
					const payload = requirePayload();
					if (!payload) return;
					void runManage(() =>
						vectorService.mergePayloadFields({
							space_id: spaceId,
							tag_name: tagName,
							field_name: fieldName,
							point_ids: splitList(pointIdsText),
							payload,
						}),
					);
				}}
				disabled={manageLoading || !pointIdsText.trim()}
			>
				{t('vector.mergePayload')}
			</button>
			<button
				class="ui-btn ui-btn-danger ui-btn-sm"
				onclick={() =>
					runManage(() =>
						vectorService.deletePayload({
							space_id: spaceId,
							tag_name: tagName,
							field_name: fieldName,
							point_ids: splitList(pointIdsText),
							keys: splitList(payloadKeysText),
						}),
					)}
				disabled={
					manageLoading ||
					!pointIdsText.trim() ||
					!payloadKeysText.trim()
				}
			>
				{t('vector.deletePayload')}
			</button>
		</div>
		{#if manageError}
			<p class="ui-error-text mt-2">{manageError}</p>
		{/if}
		{#if managePayload !== null}
			<div class="mt-3">
				<StructuredPayload payload={managePayload} />
			</div>
		{/if}
	</section>
</div>
