<script lang="ts">
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { get } from 'svelte/store';
	import { t, type MessageKey } from '$i18n';
	import { canManageUsers } from '$stores/connection';
	import PageHeader from '$components/layout/PageHeader.svelte';
	import ConfirmDialog from '$components/common/ConfirmDialog.svelte';
	import DataTable from '$components/common/DataTable.svelte';
	import ListToolbar from '$components/common/ListToolbar.svelte';
	import {
		connectionService,
		type SessionListItem,
	} from '$services/connection';
	import { notificationStore } from '$stores/notification';

	let sessions = $state<SessionListItem[]>([]);
	let loading = $state(false);
	let query = $state('');
	let page = $state(1);
	const PAGE_SIZE = 20;

	const filtered = $derived.by(() => {
		const needle = query.trim().toLowerCase();
		if (!needle) return sessions;
		return sessions.filter(
			(session) =>
				session.username.toLowerCase().includes(needle) ||
				(session.space_name ?? '').toLowerCase().includes(needle),
		);
	});
	const pageCount = $derived(
		Math.max(1, Math.ceil(filtered.length / PAGE_SIZE)),
	);
	const currentPage = $derived(Math.min(page, pageCount));
	const pageRows = $derived(
		filtered.slice((currentPage - 1) * PAGE_SIZE, currentPage * PAGE_SIZE),
	);
	const columns = $derived([
		{ key: 'id', header: 'ID' },
		{ key: 'username', header: t('common.username'), mono: true },
		{ key: 'space', header: t('users.space') },
		{ key: 'graph', header: 'Graph' },
		{ key: 'actions', header: t('common.actions') },
	]);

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

	// Pending confirmation; the dialog owns the decision, the action runs only
	// after explicit confirmation.
	let pendingConfirm = $state<{
		title: string;
		message: string;
		run: () => Promise<void>;
	} | null>(null);

	async function confirmPending() {
		const pending = pendingConfirm;
		pendingConfirm = null;
		if (pending) await pending.run();
	}

	onMount(async () => {
		if (!get(canManageUsers)) {
			await goto('/');
			return;
		}
		await loadSessions();
	});

	async function loadSessions() {
		loading = true;
		try {
			const result = await connectionService.sessions.list();
			sessions = result.sessions;
		} catch (err) {
			reportError(err, 'sessions.loadFailed');
		} finally {
			loading = false;
		}
	}

	async function terminateSession(id: number) {
		pendingConfirm = {
			title: t('sessions.terminate'),
			message: t('sessions.confirmTerminate', { id: String(id) }),
			run: async () => {
				loading = true;
				try {
					await connectionService.sessions.delete(id);
					await loadSessions();
				} catch (err) {
					reportError(err);
				} finally {
					loading = false;
				}
			},
		};
	}
</script>

<div class="ui-page-doc animate-fade-in">
	<PageHeader title={t('sessions.title')}>
		<button
			class="ui-btn ui-btn-primary ui-btn-sm"
			onclick={loadSessions}
			disabled={loading}
		>
			{loading ? t('common.loading') : t('common.refresh')}
		</button>
	</PageHeader>

	<section class="ui-card p-6">
		<ListToolbar
			bind:search={query}
			placeholder={t('sessions.search')}
			onSearchChange={() => (page = 1)}
		/>
		<DataTable
			{columns}
			rows={pageRows}
			rowKey={(session) => session.session_id}
			total={filtered.length}
			page={currentPage}
			pageSize={PAGE_SIZE}
			onPageChange={(next) => (page = next)}
			emptyMessage={t('sessions.empty')}
		>
			{#snippet cell(column, session)}
				{#if column.key === 'id'}
					<span class="ui-copyable">{session.session_id}</span>
				{:else if column.key === 'username'}
					{session.username}
				{:else if column.key === 'space'}
					{session.space_name ?? '—'}
				{:else if column.key === 'graph'}
					{session.graph_addr ?? '—'}
				{:else}
					<button
						class="ui-btn ui-btn-danger-outline ui-btn-xs"
						onclick={() => terminateSession(session.session_id)}
						disabled={loading}
					>
						{t('sessions.terminate')}
					</button>
				{/if}
			{/snippet}
		</DataTable>
	</section>
</div>

<ConfirmDialog
	open={pendingConfirm !== null}
	title={pendingConfirm?.title ?? ''}
	message={pendingConfirm?.message ?? ''}
	danger
	busy={loading}
	onConfirm={confirmPending}
	onClose={() => (pendingConfirm = null)}
/>
