<script lang="ts">
	import DataTable from '$components/common/DataTable.svelte';
	import ListToolbar from '$components/common/ListToolbar.svelte';
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { page as routePage } from '$app/state';
	import { get } from 'svelte/store';
	import { t, type MessageKey } from '$i18n';
	import { canManageUsers } from '$stores/connection';
	import { notificationStore } from '$stores/notification';
	import PageHeader from '$components/layout/PageHeader.svelte';
	import ConfirmDialog from '$components/common/ConfirmDialog.svelte';
	import { usersService, type ManagedUser } from '$services/users';
	import { DEFAULT_PAGE_SIZE } from '$config/pagination';
	import { pageCountOf, pageSlice } from '$utils/pagination';
	import { readInt, writeQuery } from '$utils/queryState';
	import { sortRows, type SortState } from '$utils/tableSort';

	const initialUrl = routePage.url;
	let users = $state<ManagedUser[]>([]);
	let serverPaged = $state(true);
	let total = $state(0);
	let listError = $state<string | null>(null);
	let loading = $state(false);
	let query = $state(initialUrl.searchParams.get('q') ?? '');
	let newUsername = $state('');
	let newPassword = $state('');
	let resetTarget = $state<string | null>(null);
	let resetPassword = $state('');
	let roleTarget = $state<string | null>(null);
	let roleSpace = $state('');
	let roleName = $state('USER');
	let ownOldPassword = $state('');
	let ownNewPassword = $state('');
	let ownConfirmPassword = $state('');

	let roleFilter = $state(initialUrl.searchParams.get('role') ?? '');
	let statusFilter = $state(initialUrl.searchParams.get('status') ?? '');
	let page = $state(readInt(initialUrl, 'page', 1));
	let pageSize = $state(readInt(initialUrl, 'pageSize', DEFAULT_PAGE_SIZE));
	const initialSortKey = initialUrl.searchParams.get('sort');
	let sort = $state<SortState | null>(
		initialSortKey
			? {
					key: initialSortKey,
					direction:
						initialUrl.searchParams.get('dir') === 'desc' ? 'desc' : 'asc',
				}
			: null,
	);

	// Fixed ladders: deriving the options from the current page would make the
	// filter list shrink to whatever this page happens to contain.
	const ROLE_OPTIONS = ['God', 'Admin', 'Dba', 'User', 'Guest'];
	const STATUS_OPTIONS = ['enabled', 'disabled'];
	const SEARCH_DEBOUNCE_MS = 250;

	// Pending confirmation; the dialog owns the decision, the action runs only
	// after explicit confirmation.
	let pendingConfirm = $state<{
		title: string;
		message: string;
		run: () => Promise<void>;
	} | null>(null);

	// The fallback track lists every user at once, so filters and paging run
	// locally; the server track only holds the current page.
	const filtered = $derived.by(() => {
		if (serverPaged) return users;
		const needle = query.trim().toLowerCase();
		return users.filter((user) => {
			const matchesQuery =
				!needle || user.username.toLowerCase().includes(needle);
			const matchesRole = !roleFilter || user.role === roleFilter;
			const matchesStatus = !statusFilter || user.status === statusFilter;
			return matchesQuery && matchesRole && matchesStatus;
		});
	});
	const view = $derived.by(() => {
		const cellValue = (user: ManagedUser, key: string) =>
			(user as unknown as Record<string, unknown>)[key];
		if (serverPaged) {
			return {
				rows: sortRows(users, sort, cellValue),
				total,
				page: Math.min(page, pageCountOf(total, pageSize)),
			};
		}
		const slice = pageSlice(filtered, page, pageSize);
		return { ...slice, rows: sortRows(slice.rows, sort, cellValue) };
	});
	const columns = $derived([
		{
			key: 'username',
			header: t('common.username'),
			mono: true,
			sortable: true,
		},
		{ key: 'role', header: t('users.role'), sortable: true },
		{ key: 'status', header: t('users.status'), sortable: true },
		{ key: 'lastActive', header: t('users.lastActive'), sortable: true },
		{ key: 'actions', header: t('common.actions') },
	]);

	// Keep the address bar in step with the list window, so a refresh or a
	// shared link restores the same view.
	$effect(() => {
		const next = writeQuery(routePage.url, {
			page: page > 1 ? String(page) : null,
			pageSize: pageSize === DEFAULT_PAGE_SIZE ? null : String(pageSize),
			q: query.trim() || null,
			role: roleFilter || null,
			status: statusFilter || null,
			sort: sort?.key ?? null,
			dir: sort ? sort.direction : null,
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
		await loadUsers();
	});

	/** Shared wrapper: one loading/error path for every mutating action, with an
	 * optional success toast so success and failure feedback stay symmetric. */
	async function runAction(
		action: () => Promise<void>,
		successKey?: MessageKey,
	) {
		loading = true;
		try {
			await action();
			if (successKey) notificationStore.success(successKey);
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

	async function loadUsers() {
		loading = true;
		listError = null;
		try {
			const result = await usersService.list({
				page,
				pageSize,
				q: query.trim(),
				role: roleFilter,
				status: statusFilter,
			});
			users = result.users;
			total = result.total;
			serverPaged = result.serverPaged;
			const clamped = Math.min(page, pageCountOf(total, pageSize));
			if (clamped !== page) {
				page = clamped;
				if (serverPaged) await loadUsers();
			}
		} catch (err) {
			listError =
				err instanceof Error ? err.message : t('notification.requestFailed');
		} finally {
			loading = false;
		}
	}

	// One debounce for the text filter so typing does not issue a request per
	// keystroke; selects apply immediately.
	let searchTimer: ReturnType<typeof setTimeout> | undefined;

	function reloadFromFirstPage(debounced: boolean) {
		page = 1;
		if (!serverPaged) return;
		if (searchTimer) clearTimeout(searchTimer);
		if (!debounced) {
			void loadUsers();
			return;
		}
		searchTimer = setTimeout(() => void loadUsers(), SEARCH_DEBOUNCE_MS);
	}

	async function createUser() {
		if (!newUsername.trim() || !newPassword.trim()) return;
		await runAction(async () => {
			await usersService.create(newUsername.trim(), newPassword);
			newUsername = '';
			newPassword = '';
			await loadUsers();
		}, 'users.createdSuccess');
	}

	function requestToggle(user: ManagedUser, enabled: boolean) {
		if (enabled) {
			void runAction(
				() =>
					usersService.setEnabled(user.username, true).then(() => loadUsers()),
				'users.statusSuccess',
			);
			return;
		}
		// Disabling locks the user out; ask first.
		pendingConfirm = {
			title: t('users.disable'),
			message: t('users.confirmDisable', { name: user.username }),
			run: async () => {
				await usersService.setEnabled(user.username, false);
				await loadUsers();
			},
		};
	}

	function requestDeleteUser(user: ManagedUser) {
		pendingConfirm = {
			title: t('users.deleteUser'),
			message: t('users.confirmDeleteUser', { name: user.username }),
			run: async () => {
				await usersService.drop(user.username);
				await loadUsers();
			},
		};
	}

	async function confirmPending() {
		const pending = pendingConfirm;
		if (!pending) return;
		pendingConfirm = null;
		await runAction(pending.run, 'users.statusSuccess');
	}

	async function submitReset(user: ManagedUser) {
		if (!resetPassword.trim()) return;
		await runAction(async () => {
			await usersService.resetPassword(user.username, resetPassword);
			resetTarget = null;
			resetPassword = '';
			await loadUsers();
		}, 'users.resetSuccess');
	}

	async function submitGrant(user: ManagedUser) {
		if (!roleSpace.trim() || !roleName.trim()) return;
		await runAction(async () => {
			await usersService.grant(
				user.username,
				roleName.trim(),
				roleSpace.trim(),
			);
			roleTarget = null;
			await loadUsers();
		}, 'users.roleSuccess');
	}

	async function submitRevoke(user: ManagedUser) {
		if (!roleSpace.trim() || !roleName.trim()) return;
		await runAction(async () => {
			await usersService.revoke(
				user.username,
				roleName.trim(),
				roleSpace.trim(),
			);
			roleTarget = null;
			await loadUsers();
		}, 'users.roleSuccess');
	}

	async function submitOwnPassword() {
		if (!ownOldPassword.trim() || !ownNewPassword.trim()) return;
		if (ownNewPassword !== ownConfirmPassword) {
			notificationStore.warning('users.passwordMismatch');
			return;
		}
		await runAction(async () => {
			await usersService.changeOwnPassword(ownOldPassword, ownNewPassword);
			ownOldPassword = '';
			ownNewPassword = '';
			ownConfirmPassword = '';
		}, 'users.passwordChangedSuccess');
	}
</script>

<div class="ui-page-doc animate-fade-in">
	<PageHeader title={t('users.title')}>
		<button
			class="ui-btn ui-btn-primary ui-btn-sm"
			onclick={loadUsers}
			disabled={loading}
		>
			{loading ? t('common.loading') : t('common.refresh')}
		</button>
	</PageHeader>

	{#if !serverPaged}
		<p class="ui-alert ui-alert-warn">
			{t('users.queryFallback')}
		</p>
	{/if}

	<section class="ui-card p-6">
		<h2 class="ui-section-title">
			{t('users.create')}
		</h2>
		<div class="flex flex-wrap gap-2 text-sm">
			<input
				class="ui-input ui-input-sm"
				placeholder={t('common.username')}
				bind:value={newUsername}
				disabled={loading}
			/>
			<input
				type="password"
				class="ui-input ui-input-sm"
				placeholder={t('common.password')}
				bind:value={newPassword}
				disabled={loading}
			/>
			<button
				class="ui-btn ui-btn-primary ui-btn-sm"
				onclick={createUser}
				disabled={loading || !newUsername.trim() || !newPassword.trim()}
			>
				{t('common.create')}
			</button>
		</div>
	</section>

	<section class="ui-card p-6">
		<h2 class="ui-section-title">
			{t('users.changeOwnPassword')}
		</h2>
		<div class="flex flex-wrap gap-2 text-sm">
			<input
				type="password"
				class="ui-input ui-input-sm"
				placeholder={t('users.oldPassword')}
				bind:value={ownOldPassword}
				disabled={loading}
			/>
			<input
				type="password"
				class="ui-input ui-input-sm"
				placeholder={t('users.newPassword')}
				bind:value={ownNewPassword}
				disabled={loading}
			/>
			<input
				type="password"
				class="ui-input ui-input-sm"
				placeholder={t('users.confirmPassword')}
				bind:value={ownConfirmPassword}
				disabled={loading}
			/>
			<button
				class="ui-btn ui-btn-primary ui-btn-sm"
				onclick={submitOwnPassword}
				disabled={loading || !ownOldPassword.trim() || !ownNewPassword.trim()}
			>
				{t('common.save')}
			</button>
		</div>
	</section>

	<section class="ui-card p-6">
		<ListToolbar
			bind:search={query}
			placeholder={t('users.search')}
			onSearchChange={() => reloadFromFirstPage(true)}
		>
			<select
				class="ui-input ui-input-sm"
				aria-label={t('users.role')}
				value={roleFilter}
				onchange={(event) => {
					roleFilter = event.currentTarget.value;
					reloadFromFirstPage(false);
				}}
			>
				<option value="">{t('common.all')} · {t('users.role')}</option>
				{#each ROLE_OPTIONS as option (option)}
					<option value={option}>{option}</option>
				{/each}
			</select>
			<select
				class="ui-input ui-input-sm"
				aria-label={t('users.status')}
				value={statusFilter}
				onchange={(event) => {
					statusFilter = event.currentTarget.value;
					reloadFromFirstPage(false);
				}}
			>
				<option value="">{t('common.all')} · {t('users.status')}</option>
				{#each STATUS_OPTIONS as option (option)}
					<option value={option}>{option}</option>
				{/each}
			</select>
		</ListToolbar>
		<DataTable
			{columns}
			rows={view.rows}
			rowKey={(user) => user.username}
			total={view.total}
			page={view.page}
			{pageSize}
			onPageChange={(next) => {
				page = next;
				if (serverPaged) void loadUsers();
			}}
			onPageSizeChange={(size) => {
				pageSize = size;
				reloadFromFirstPage(false);
			}}
			{loading}
			error={listError}
			emptyMessage={t('users.empty')}
			{sort}
			onSortChange={(next) => (sort = next)}
		>
			{#snippet cell(column, user)}
				{#if column.key === 'username'}
					<span class="ui-copyable">{user.username}</span>
				{:else if column.key === 'role'}
					{user.role ?? '—'}
				{:else if column.key === 'status'}
					{user.status ?? (!serverPaged ? '—' : t('users.enabled'))}
				{:else if column.key === 'lastActive'}
					{user.lastActive ?? '—'}
				{:else}
					<div class="flex flex-wrap gap-2">
						<button
							class="ui-btn ui-btn-ghost ui-btn-sm"
							onclick={() =>
								(resetTarget =
									resetTarget === user.username ? null : user.username)}
						>
							{t('users.resetPassword')}
						</button>
						{#if serverPaged}
							<button
								class="ui-btn ui-btn-ghost ui-btn-sm"
								onclick={() => requestToggle(user, false)}
								disabled={loading}
							>
								{t('users.disable')}
							</button>
							<button
								class="ui-btn ui-btn-ghost ui-btn-sm"
								onclick={() => requestToggle(user, true)}
								disabled={loading}
							>
								{t('users.enable')}
							</button>
						{/if}
						<button
							class="ui-btn ui-btn-ghost ui-btn-sm"
							onclick={() =>
								(roleTarget =
									roleTarget === user.username ? null : user.username)}
						>
							{t('users.grant')}
						</button>
						<button
							class="ui-btn ui-btn-danger-outline ui-btn-xs"
							onclick={() => requestDeleteUser(user)}
							disabled={loading}
						>
							{t('users.deleteUser')}
						</button>
					</div>
					{#if roleTarget === user.username}
						<div class="mt-2 flex flex-wrap gap-2">
							<input
								class="ui-input ui-input-sm"
								placeholder={t('users.space')}
								bind:value={roleSpace}
								disabled={loading}
							/>
							<input
								class="ui-input ui-input-sm"
								placeholder={t('users.role')}
								bind:value={roleName}
								disabled={loading}
							/>
							<button
								class="ui-btn ui-btn-primary ui-btn-sm"
								onclick={() => submitGrant(user)}
								disabled={loading || !roleSpace.trim() || !roleName.trim()}
							>
								{t('users.grant')}
							</button>
							<button
								class="ui-btn ui-btn-ghost ui-btn-sm"
								onclick={() => submitRevoke(user)}
								disabled={loading || !roleSpace.trim() || !roleName.trim()}
							>
								{t('users.revoke')}
							</button>
						</div>
					{/if}
					{#if resetTarget === user.username}
						<div class="mt-2 flex gap-2">
							<input
								type="password"
								class="ui-input ui-input-sm"
								placeholder={t('common.password')}
								bind:value={resetPassword}
								disabled={loading}
							/>
							<button
								class="ui-btn ui-btn-primary ui-btn-sm"
								onclick={() => submitReset(user)}
								disabled={loading || !resetPassword.trim()}
							>
								{t('common.save')}
							</button>
						</div>
					{/if}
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
