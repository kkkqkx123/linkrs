<script lang="ts">
	import {
		getLocale,
		setLocale,
		SUPPORTED_LOCALES,
		type Locale,
		t,
	} from '$i18n';

	// Endonyms: a language is named in itself, so these are never translated.
	const LABELS: Record<Locale, string> = { en: 'English', zh: '中文' };

	const current = getLocale();
</script>

<div class="ui-seg-group" role="group" aria-label={t('common.language')}>
	{#each SUPPORTED_LOCALES as code (code)}
		<button
			lang={code}
			aria-pressed={current === code}
			class="ui-seg {current === code ? 'ui-seg-active' : ''}"
			// Switching the locale reloads the document, which is what re-renders
			// every message in the active language.
			onclick={() => setLocale(code)}
		>
			{LABELS[code]}
		</button>
	{/each}
</div>
