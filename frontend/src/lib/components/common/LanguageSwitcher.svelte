<script lang="ts">
	import {
		getLocale,
		setLocale,
		SUPPORTED_LOCALES,
		type Locale,
		type MessageKey,
		t,
	} from '$i18n';

	// Endonyms: a language is named in itself, so the catalogue holds the same
	// text in every locale and the source stays free of non-English literals.
	const LABELS: Record<Locale, MessageKey> = {
		en: 'locale.name.en',
		zh: 'locale.name.zh',
	};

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
			{t(LABELS[code])}
		</button>
	{/each}
</div>
