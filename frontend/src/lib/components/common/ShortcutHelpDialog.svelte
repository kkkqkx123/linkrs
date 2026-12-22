<script lang="ts">
	import { fromStore } from 'svelte/store';
	import Modal from '$components/common/Modal.svelte';
	import { t } from '$i18n';
	import { closeShortcutHelp, shortcutHelpOpen } from '$stores/ui';

	const open = fromStore(shortcutHelpOpen);

	const globalRows: Array<{ keys: string[]; label: () => string }> = [
		{ keys: ['Ctrl', 'K'], label: () => t('shortcuts.palette') },
		{ keys: ['?'], label: () => t('shortcuts.help') },
	];
	const consoleRows: Array<{ keys: string[]; label: () => string }> = [
		{ keys: ['Ctrl', 'Enter'], label: () => t('shortcuts.execute') },
		{ keys: ['Ctrl', 'L'], label: () => t('shortcuts.focusEditor') },
		{ keys: ['Ctrl', 'H'], label: () => t('shortcuts.history') },
		{ keys: ['1', '2', '3'], label: () => t('shortcuts.views') },
	];
</script>

<Modal
	open={open.current}
	title={t('shortcuts.title')}
	size="sm"
	onClose={closeShortcutHelp}
>
	<div class="space-y-5 text-sm">
		<section>
			<h3 class="text-xs font-medium text-muted uppercase mb-2">
				{t('shortcuts.global')}
			</h3>
			<ul class="ui-kv-list">
				{#each globalRows as row (row.label())}
					<li>
						<span class="flex gap-1">
							{#each row.keys as key (key)}
								<kbd class="ui-kbd">{key}</kbd>
							{/each}
						</span>
						<span class="text-ink">{row.label()}</span>
					</li>
				{/each}
			</ul>
		</section>
		<section>
			<h3 class="text-xs font-medium text-muted uppercase mb-2">
				{t('shortcuts.console')}
			</h3>
			<ul class="ui-kv-list">
				{#each consoleRows as row (row.label())}
					<li>
						<span class="flex gap-1">
							{#each row.keys as key (key)}
								<kbd class="ui-kbd">{key}</kbd>
							{/each}
						</span>
						<span class="text-ink">{row.label()}</span>
					</li>
				{/each}
			</ul>
		</section>
	</div>
</Modal>
