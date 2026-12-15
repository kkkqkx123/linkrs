<script lang="ts">
	import { t, type MessageKey } from '$i18n';
	import PageHeader from '$components/layout/PageHeader.svelte';
	import DataTable from '$components/common/DataTable.svelte';
	import ListToolbar from '$components/common/ListToolbar.svelte';
	import { transferService } from '$services/transfer';
	import { resolveSessionId } from '$utils/http';
	import { storage } from '$utils/storage';
	import { notificationStore } from '$stores/notification';

	let space = $state('');
	let format = $state('csv');
	let targetType = $state('tag');
	let targetName = $state('');
	let batchSize = $state(1000);
	let importId = $state('');
	let exportQuery = $state('');
	let exportFormat = $state<'csv' | 'jsonl'>('csv');
	let files = $state<FileList | null>(null);

	let loading = $state(false);
	let resultText = $state('');

	interface TransferRecord {
		at: number;
		kind: string;
		summary: string;
	}

	const RECORDS_KEY = 'transfer.records';
	let records = $state<TransferRecord[]>(
		storage.get<TransferRecord[]>(RECORDS_KEY, []) ?? [],
	);

	let recordQuery = $state('');
	let recordPage = $state(1);
	const PAGE_SIZE = 20;
	const filteredRecords = $derived.by(() => {
		const needle = recordQuery.trim().toLowerCase();
		if (!needle) return records;
		return records.filter(
			(record) =>
				record.kind.toLowerCase().includes(needle) ||
				record.summary.toLowerCase().includes(needle),
		);
	});
	const recordPageCount = $derived(
		Math.max(1, Math.ceil(filteredRecords.length / PAGE_SIZE)),
	);
	const recordCurrentPage = $derived(Math.min(recordPage, recordPageCount));
	const recordRows = $derived(
		filteredRecords.slice(
			(recordCurrentPage - 1) * PAGE_SIZE,
			recordCurrentPage * PAGE_SIZE,
		),
	);
	const recordColumns = $derived([
		{ key: 'time', header: t('transfer.recordTime'), mono: true },
		{ key: 'kind', header: t('common.type'), mono: true },
		{ key: 'summary', header: t('transfer.recordSummary'), mono: true },
	]);

	// Local operation trace of the existing import/export calls. It is a
	// logical transfer log only, never presented as backup or restore.
	function pushRecord(kind: string, summary: string) {
		records = [...records, { at: Date.now(), kind, summary }].slice(-50);
		storage.set(RECORDS_KEY, records);
	}

	function clearRecords() {
		records = [];
		storage.remove(RECORDS_KEY);
	}

	function reportError(
		err: unknown,
		key: MessageKey = 'notification.requestFailed',
	) {
		notificationStore.error(
			key,
			undefined,
			err instanceof Error ? err.message : undefined,
		);
	}

	function stringify(payload: unknown): string {
		try {
			return JSON.stringify(payload, null, 2);
		} catch {
			return String(payload ?? '');
		}
	}

	async function runImport() {
		const file = files?.[0];
		if (!file) {
			notificationStore.warning('transfer.pickFile');
			return;
		}
		loading = true;
		try {
			const payload = await transferService.importFile({
				space,
				format,
				target_type: targetType,
				target_name: targetName,
				batch_size: batchSize,
				file,
			});
			resultText = stringify(payload);
			pushRecord(
				'import',
				`${format} -> ${targetType} ${targetName} (${file.name})`,
			);
		} catch (err) {
			reportError(err);
		} finally {
			loading = false;
		}
	}

	async function runImportStatus() {
		loading = true;
		try {
			resultText = stringify(await transferService.importStatus(importId));
			pushRecord('status', importId);
		} catch (err) {
			reportError(err);
		} finally {
			loading = false;
		}
	}

	async function runExport() {
		const sessionId = resolveSessionId();
		if (sessionId === undefined) {
			notificationStore.warning('notification.missingSessionForExport');
			return;
		}
		loading = true;
		try {
			const blob = await transferService.exportQuery(
				exportQuery,
				exportFormat,
				sessionId,
			);
			const url = URL.createObjectURL(blob);
			const link = document.createElement('a');
			link.href = url;
			link.download = `export_${Date.now()}.${exportFormat}`;
			document.body.appendChild(link);
			link.click();
			document.body.removeChild(link);
			URL.revokeObjectURL(url);
			resultText = t('transfer.exported');
			pushRecord('export', `${exportFormat} (${exportQuery.slice(0, 80)})`);
		} catch (err) {
			reportError(err, 'notification.serverExportFailed');
		} finally {
			loading = false;
		}
	}
</script>

<div class="ui-page-doc animate-fade-in">
	<PageHeader title={t('sidebar.transfer')} />

	<section class="ui-card p-6">
		<h2 class="ui-section-title">
			{t('transfer.import')}
		</h2>
		<div class="grid grid-cols-2 lg:grid-cols-4 gap-2 text-sm mb-3">
			<label class="ui-field">
				{t('transfer.space')}
				<input class="ui-input ui-input-sm font-mono" bind:value={space} />
			</label>
			<label class="ui-field">
				{t('transfer.format')}
				<select class="ui-input ui-input-sm" bind:value={format}>
					<option value="csv">csv</option>
					<option value="json">json</option>
					<option value="jsonl">jsonl</option>
				</select>
			</label>
			<label class="ui-field">
				{t('transfer.targetType')}
				<select class="ui-input ui-input-sm" bind:value={targetType}>
					<option value="tag">tag</option>
					<option value="vertex">vertex</option>
					<option value="edge">edge</option>
				</select>
			</label>
			<label class="ui-field">
				{t('transfer.targetName')}
				<input class="ui-input ui-input-sm font-mono" bind:value={targetName} />
			</label>
		</div>
		<div class="grid md:grid-cols-2 gap-2 text-sm mb-3">
			<label class="ui-field">
				{t('batch.size')}
				<input
					type="number"
					class="ui-input ui-input-sm font-mono"
					bind:value={batchSize}
				/>
			</label>
			<label class="ui-field">
				{t('transfer.file')}
				<input
					type="file"
					class="text-xs text-muted"
					onchange={(e) => {
						files = e.currentTarget.files;
					}}
				/>
			</label>
		</div>
		<div class="ui-toolbar">
			<button
				class="ui-btn ui-btn-primary ui-btn-sm"
				onclick={runImport}
				disabled={loading}
			>
				{t('transfer.runImport')}
			</button>
			<input
				class="ui-input ui-input-sm font-mono"
				placeholder={t('transfer.jobId')}
				bind:value={importId}
			/>
			<button
				class="ui-btn ui-btn-ghost ui-btn-sm"
				onclick={runImportStatus}
				disabled={loading || !importId}
			>
				{t('common.status')}
			</button>
		</div>
	</section>

	<section class="ui-card p-6">
		<h2 class="ui-section-title">
			{t('transfer.export')}
		</h2>
		<label class="ui-field mb-3">
			{t('transfer.query')}
			<textarea
				rows="3"
				class="ui-input ui-input-sm font-mono"
				bind:value={exportQuery}></textarea>
		</label>
		<div class="flex flex-wrap items-center gap-2">
			<select class="ui-input ui-input-sm" bind:value={exportFormat}>
				<option value="csv">csv</option>
				<option value="jsonl">jsonl</option>
			</select>
			<button
				class="ui-btn ui-btn-primary ui-btn-sm"
				onclick={runExport}
				disabled={loading || !exportQuery}
			>
				{t('transfer.runExport')}
			</button>
		</div>
	</section>

	{#if resultText}
		<section class="ui-card p-6">
			<pre class="ui-pre">{resultText}</pre>
		</section>
	{/if}

	<section class="ui-card p-6">
		<h2 class="ui-section-title">
			{t('transfer.records')}
		</h2>
		<ListToolbar
			bind:search={recordQuery}
			placeholder={t('transfer.searchRecords')}
			onSearchChange={() => (recordPage = 1)}
		>
			{#snippet actions()}
				<button
					class="ui-btn ui-btn-ghost ui-btn-sm"
					onclick={clearRecords}
					disabled={records.length === 0}
				>
					{t('common.clear')}
				</button>
			{/snippet}
		</ListToolbar>
		<DataTable
			columns={recordColumns}
			rows={recordRows}
			rowKey={(record) => `${record.at}-${record.kind}-${record.summary}`}
			total={filteredRecords.length}
			page={recordCurrentPage}
			pageSize={PAGE_SIZE}
			onPageChange={(next) => (recordPage = next)}
			emptyMessage={t('transfer.recordsEmpty')}
		>
			{#snippet cell(column, record)}
				{#if column.key === 'time'}
					{new Date(record.at).toLocaleString()}
				{:else if column.key === 'kind'}
					{record.kind}
				{:else}
					<span class="break-all">{record.summary}</span>
				{/if}
			{/snippet}
		</DataTable>
	</section>
</div>
