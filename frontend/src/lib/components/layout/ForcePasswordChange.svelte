<script lang="ts">
	import { goto } from '$app/navigation';
	import { t } from '$i18n';
	import { connectionStore } from '$stores/connection';
	import { notificationStore } from '$stores/notification';
	import { usersService } from '$services/users';
	import { describeError, reportError } from '$utils/errorReport';

	let oldPassword = $state('');
	let newPassword = $state('');
	let confirmPassword = $state('');
	let busy = $state(false);
	let errorMessage = $state('');

	const formValid = $derived(
		oldPassword.trim() !== '' &&
			newPassword.trim() !== '' &&
			confirmPassword.trim() !== '',
	);

	async function submit(event: Event) {
		event.preventDefault();
		if (!formValid || busy) return;
		if (newPassword !== confirmPassword) {
			errorMessage = t('users.passwordMismatch');
			return;
		}
		busy = true;
		errorMessage = '';
		try {
			await usersService.changeOwnPassword(oldPassword, newPassword);
			connectionStore.clearMustChangePassword();
			notificationStore.success('users.passwordChangedSuccess');
			await goto('/');
		} catch (err) {
			errorMessage = describeError(err) ?? t('notification.requestFailed');
			reportError(err);
		} finally {
			busy = false;
		}
	}

	async function logout() {
		await connectionStore.logout();
		await goto('/login');
	}
</script>

<div
	class="min-h-dvh flex items-center justify-center bg-page px-4 transition-colors duration-300"
>
	<div class="ui-card p-8 w-full max-w-[420px]">
		<h1 class="ui-section-title text-center">
			{t('login.changeRequiredTitle')}
		</h1>
		<p class="text-xs text-center text-muted mb-6">
			{t('login.changeRequiredHint')}
		</p>
		<form onsubmit={submit}>
			{#if errorMessage}
				<div class="ui-alert ui-alert-error mb-5 text-sm">
					{errorMessage}
				</div>
			{/if}
			<div class="mb-4">
				<label class="block text-sm font-medium text-ink mb-2" for="old-password">
					{t('users.oldPassword')}
				</label>
				<input
					id="old-password"
					type="password"
					class="ui-input w-full"
					bind:value={oldPassword}
					disabled={busy}
				/>
			</div>
			<div class="mb-4">
				<label class="block text-sm font-medium text-ink mb-2" for="new-password">
					{t('users.newPassword')}
				</label>
				<input
					id="new-password"
					type="password"
					class="ui-input w-full"
					bind:value={newPassword}
					disabled={busy}
				/>
			</div>
			<div class="mb-6">
				<label
					class="block text-sm font-medium text-ink mb-2"
					for="confirm-password"
				>
					{t('users.confirmPassword')}
				</label>
				<input
					id="confirm-password"
					type="password"
					class="ui-input w-full"
					bind:value={confirmPassword}
					disabled={busy}
				/>
			</div>
			<button
				type="submit"
				class="ui-btn ui-btn-primary w-full"
				disabled={!formValid || busy}
			>
				{busy ? t('common.loading') : t('common.save')}
			</button>
			<button
				type="button"
				class="ui-btn ui-btn-ghost w-full mt-2"
				onclick={logout}
				disabled={busy}
			>
				{t('common.logout')}
			</button>
		</form>
	</div>
</div>
