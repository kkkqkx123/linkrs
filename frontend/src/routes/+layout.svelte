<script lang="ts">
	import '../app.css';
	import { onMount } from 'svelte';
	import { fromStore } from 'svelte/store';
	import { theme } from '$stores/theme';
	import Toast from '$components/common/Toast.svelte';
	import { reportError } from '$utils/errorReport';
	import { t } from '$i18n';

	let { children } = $props();

	const themeState = fromStore(theme);

	// Tailwind's dark variant keys off an ancestor `.dark` class, so the whole
	// document carries it rather than a wrapper element.
	$effect(() => {
		document.documentElement.classList.toggle(
			'dark',
			themeState.current === 'dark',
		);
	});

	onMount(() => {
		const onError = (event: ErrorEvent) => {
			console.error('Uncaught error:', event.error ?? event.message);
			reportError(event.error ?? event.message);
		};
		const onRejection = (event: PromiseRejectionEvent) => {
			console.error('Unhandled rejection:', event.reason);
			reportError(event.reason);
		};
		window.addEventListener('error', onError);
		window.addEventListener('unhandledrejection', onRejection);
		return () => {
			window.removeEventListener('error', onError);
			window.removeEventListener('unhandledrejection', onRejection);
		};
	});
</script>

<svelte:head>
	<title>{t('app.title')}</title>
</svelte:head>

{@render children()}
<Toast />
