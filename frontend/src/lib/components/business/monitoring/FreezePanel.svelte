<script lang="ts">
	import { onMount } from 'svelte';
	import ConfirmDialog from '$components/common/ConfirmDialog.svelte';
	import { t } from '$i18n';
	import { statisticsService } from '$services/statistics';
	import { notificationStore } from '$stores/notification';
	import { formatCount } from '$utils/metricsFormat';

	interface FreezeStats {
		enabled?: boolean;
		freeze_count?: number;
		last_freeze_duration_ms?: number;
		current_delta_edges?: number;
		total_frozen_edges?: number;
		message?: string | null;
	}

	let {
		onAudit,
	}: {
		onAudit?: (kind: string, summary: string) => void;
	} = $props();

	let stats = $state<FreezeStats | null>(null);
	let loading = $state(false);
	let error = $state<string | null>(null);
	let confirmOpen = $state(false);

	async function loadFreeze() {
		loading = true;
		error = null;
		try {
			stats = (await statisticsService.freeze()) as FreezeStats;
		} catch (err) {
			error =
				err instanceof Error
					? err.message
					: t('monitoring.freezeLoadFailed');
		} finally {
			loading = false;
		}
	}

	async function triggerFreeze() {
		confirmOpen = false;
		loading = true;
		try {
			await statisticsService.triggerFreeze();
			notificationStore.success('monitoring.freezeTriggered');
			onAudit?.('freeze', 'background freeze triggered');
			await loadFreeze();
		} catch (err) {
			notificationStore.error(
				'notification.requestFailed',
				undefined,
				err instanceof Error ? err.message : undefined,
			);
		} finally {
			loading = false;
		}
	}

	const disabled = $derived(stats !== null && stats.enabled === false);

	onMount(loadFreeze);
</script>

<section class="ui-card p-6">
	<div class="flex items-center justify-between mb-3 gap-2">
		<h2 class="ui-section-title mb-0">
			{t('monitoring.freezeStats')}
		</h2>
		<div class="flex items-center gap-2">
			<button
				class="ui-btn ui-btn-soft ui-btn-sm"
				onclick={loadFreeze}
				disabled={loading}
			>
				{loading ? t('common.loading') : t('common.refresh')}
			</button>
			<button
				class="ui-btn ui-btn-primary ui-btn-sm"
				onclick={() => (confirmOpen = true)}
				disabled={loading || !stats || disabled}
			>
				{t('monitoring.freezeTrigger')}
			</button>
		</div>
	</div>
	{#if error}
		<p class="ui-alert ui-alert-warn">{error}</p>
	{:else if disabled}
		<p class="text-sm text-muted">
			{stats?.message || t('monitoring.freezeDisabled')}
		</p>
	{:else}
		<div class="grid grid-cols-2 md:grid-cols-4 gap-3 text-sm">
			<div>
				<div class="text-muted text-xs">
					{t('monitoring.freezeCount')}
				</div>
				<div class="font-mono text-ink">
					{formatCount(stats?.freeze_count)}
				</div>
			</div>
			<div>
				<div class="text-muted text-xs">
					{t('monitoring.freezeLastDuration')}
				</div>
				<div class="font-mono text-ink">
					{stats?.last_freeze_duration_ms !== undefined &&
					stats?.last_freeze_duration_ms !== null
						? `${String(stats.last_freeze_duration_ms)} ms`
						: '—'}
				</div>
			</div>
			<div>
				<div class="text-muted text-xs">
					{t('monitoring.freezeCurrentDelta')}
				</div>
				<div class="font-mono text-ink">
					{formatCount(stats?.current_delta_edges)}
				</div>
			</div>
			<div>
				<div class="text-muted text-xs">
					{t('monitoring.freezeTotalFrozen')}
				</div>
				<div class="font-mono text-ink">
					{formatCount(stats?.total_frozen_edges)}
				</div>
			</div>
		</div>
	{/if}
</section>

<ConfirmDialog
	open={confirmOpen}
	title={t('monitoring.freezeTriggerTitle')}
	message={t('monitoring.freezeTriggerConfirm')}
	busy={loading}
	onConfirm={triggerFreeze}
	onClose={() => (confirmOpen = false)}
/>
