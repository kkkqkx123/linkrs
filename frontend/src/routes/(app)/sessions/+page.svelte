<script lang="ts">
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { page as routePage } from '$app/state';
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
	import { DEFAULT_PAGE_SIZE } from '$config/pagination';
	import { pageCountOf } from '$utils/pagination';
	import { readInt, writeQuery } from '$utils/queryState';
	import { sortRows, type SortState } from '$utils/tableSort';

	const initialUrl = routePage.url;
	let sessions = $state<SessionListItem[]>([]);
	let total = $state(0);
	let listError = $state<string | null>(null);
	let loading = $state(false);
	let query = $state(initialUrl.searchParams.get('q') ?? '');
	let page = $state(readInt(initialUrl, 'page', 1));
	let pageSize = $state(readInt(initialUrl, 'pageSize', DEFAULT_PAGE_SIZE));
	const SEARCH_DEBOUNCE_MS = 250;

	// Session listing is server-paged and the endpoint has no sort parameter,
	// so sorting orders the current page only.
	let sort = $state<SortState | null>(null);
	const currentPage = $derived(Math.min(page, pageCountOf(total, pageSize)));
	const sortedSessions = $derived(
		sortRows(
			sessions,
			sort,
			(session, key) =>
				(session as unknown as Record<string, unknown>)[key],
		),
	);
	const columns = $derived([
		{ key: 'id', header: 'ID', sortable: true },
		{
			key: 'username',
			header: t('common.username'),
			mono: true,
			sortable: true,
		},
		{ key: 'space', header: t('users.space'), sortable: true },
		{ key: 'graph', header: 'Graph', sortable: true },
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

	// Keep the address bar in step with the list window, so a refresh or a
	// shared link restores the same view.
	$effect(() => {
		const next = writeQuery(routePage.url, {
			page: page > 1 ? String(page) : null,
			pageSize: pageSize === DEFAULT_PAGE_SIZE ? null : String(pageSize),
			q: query.trim() || null,
		});
		if (next.search === routePage.url.search) return;
		void goto(`?${next.searchParams.toString()}`, {
			replace: true,
			reset: false,
		});
	});

	onMount(async () => {
		if (!get(canManageUsers)) {
			await goto('/');
			return;
		}
		await loadSessions();
	});

	async function loadSessions() {
		loading = true;
		listError = null;
		try {
			const result = await connectionService.sessions.list({
				page,
				pageSize,
				q: query.trim(),
			});
			sessions = result.sessions;
			total = result.total;
			const clamped = Math.min(page, pageCountOf(total, pageSize));
			if (clamped !== page) {
				page = clamped;
				await loadSessions();
			}
		} catch (err) {
			listError =
				err instanceof Error ? err.message : t('notification.requestFailed');
		} finally {
			loading = false;
		}
	}

	let searchTimer: ReturnType<typeof setTimeout> | undefined;

	function reloadFromFirstPage(debounced: boolean) {
		page = 1;
		if (searchTimer) clearTimeout(searchTimer);
		if (!debounced) {
			void loadSessions();
			return;
		}
		searchTimer = setTimeout(() => void loadSessions(), SEARCH_DEBOUNCE_MS);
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
			onSearchChange={() => reloadFromFirstPage(true)}
		/>
		<DataTable
			{columns}
			rows={sortedSessions}
			rowKey={(session) => session.session_id}
			{total}
			page={currentPage}
			{pageSize}
			onPageChange={(next) => {
				page = next;
				void loadSessions();
			}}
			onPageSizeChange={(size) => {
				pageSize = size;
				reloadFromFirstPage(false);
			}}
			{loading}
			error={listError}
			emptyMessage={t('sessions.empty')}
			{sort}
			onSortChange={(next) => (sort = next)}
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
