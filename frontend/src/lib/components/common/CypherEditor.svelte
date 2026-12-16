<script lang="ts">
	import { onDestroy } from 'svelte';
	import { get } from 'svelte/store';
	import type * as Monaco from 'monaco-editor/editor/editor.api.js';
	import { schemaStore } from '$stores/schema';
	import {
		CYPHER_LANGUAGE_ID,
		registerCypherLanguage,
		registerCypherCompletions,
		registerHistoryCompletion,
		updateSchemaHighlighting,
	} from '$utils/monacoCypher';
	import { getQueryAtCursor } from '$utils/gql';
	import { t } from '$i18n';

	let {
		value = $bindable(''),
		isDark = false,
		language = CYPHER_LANGUAGE_ID,
		placeholder = '',
		height = '10rem',
		onExecute,
		onCursorStatement,
		historyProvider,
	}: {
		value?: string;
		isDark?: boolean;
		language?: string;
		placeholder?: string;
		height?: string;
		/** Receives the text to run: the selection, the statement under the cursor, or the whole buffer. */
		onExecute?: (text: string) => void;
		/** Reports the statement under the caret so background validation can target just that statement. */
		onCursorStatement?: (text: string) => void;
		/** Supplies past statements for slash-triggered history completion. */
		historyProvider?: () => string[];
	} = $props();

	let containerEl = $state<HTMLDivElement>();
	let editor: Monaco.editor.IStandaloneCodeEditor | null = null;
	let monacoRef: typeof Monaco | null = null;
	let completionsDisposable: Monaco.IDisposable | null = null;
	let historyDisposable: Monaco.IDisposable | null = null;
	let applyingExternalValue = false;
	// The height prop is only read as the initial value; afterwards the
	// user-driven resize handler is the single source of truth for the size.
	// svelte-ignore state_referenced_locally
	let currentHeight = $state(height);
	let dragStartY = 0;
	let dragStartHeight = 0;

	/**
	 * Resolve what to execute for the current editor state: an explicit
	 * selection wins, otherwise the statement the caret sits in, otherwise the
	 * full buffer. This mirrors how most graph consoles behave so a script can
	 * be run statement-by-statement without manually selecting text.
	 */
	function resolveExecutionText(
		instance: Monaco.editor.IStandaloneCodeEditor,
	): string {
		const selection = instance.getSelection();
		const model = instance.getModel();
		if (!model || !selection) return instance.getValue();
		const hasSelection = !selection.isEmpty();
		if (hasSelection) {
			return model.getValueInRange(selection);
		}
		const full = instance.getValue();
		const offset = model.getOffsetAt(selection.getStartPosition());
		const { query } = getQueryAtCursor(full, offset);
		return query.trim() ? query : full;
	}

	/**
	 * Focus the editor without moving the caret.
	 */
	export function focus(): void {
		editor?.focus();
	}

	/**
	 * Move the caret to a 1-based line and column, reveal the line, and focus
	 * the editor. Used for jumping to query error positions reported by the server.
	 */
	export function jumpToPosition(line: number, column: number): void {
		if (!editor) return;
		const safeLine = Math.max(1, Math.floor(line) || 1);
		const safeColumn = Math.max(1, Math.floor(column) || 1);
		editor.setPosition({ lineNumber: safeLine, column: safeColumn });
		editor.revealLineInCenter(safeLine);
		editor.focus();
	}

	async function initEditor() {
		if (!containerEl || editor) return;
		// Load Monaco lazily so the editor bundle stays out of the initial chunk.
		const { monaco } = await import('$utils/monacoSetup');
		if (!containerEl) return;
		monacoRef = monaco;
		registerCypherLanguage(monaco);
		completionsDisposable = registerCypherCompletions(monaco, () =>
			get(schemaStore),
		);
		if (historyProvider) {
			historyDisposable = registerHistoryCompletion(monaco, historyProvider);
		}
		defineTheme(monaco);

		const instance = monaco.editor.create(containerEl, {
			value,
			language,
			theme: isDark ? 'linkrs-dark' : 'linkrs-light',
			automaticLayout: true,
			minimap: { enabled: false },
			fontSize: 13,
			scrollBeyondLastLine: false,
			lineNumbers: 'on',
			renderLineHighlight: 'line',
			placeholder,
		});
		editor = instance;

		const reportCursorStatement = () => {
			if (!onCursorStatement) return;
			const model = instance.getModel();
			const pos = instance.getPosition();
			const full = instance.getValue();
			if (!model || !pos) {
				onCursorStatement(full);
				return;
			}
			const offset = model.getOffsetAt(pos);
			const { query } = getQueryAtCursor(full, offset);
			onCursorStatement(query.trim() ? query : full);
		};

		instance.onDidChangeModelContent(() => {
			const next = instance.getValue();
			if (next !== value) {
				applyingExternalValue = true;
				value = next;
				applyingExternalValue = false;
			}
			reportCursorStatement();
		});
		instance.onDidChangeCursorPosition(() => {
			reportCursorStatement();
		});
		reportCursorStatement();

		instance.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.Enter, () => {
			onExecute?.(resolveExecutionText(instance));
		});
		instance.addCommand(monaco.KeyMod.Shift | monaco.KeyCode.Enter, () => {
			onExecute?.(resolveExecutionText(instance));
		});
		instance.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.KeyZ, () => {
			instance.trigger('keyboard', 'undo', null);
		});
		instance.addCommand(
			monaco.KeyMod.CtrlCmd | monaco.KeyMod.Shift | monaco.KeyCode.KeyZ,
			() => {
				instance.trigger('keyboard', 'redo', null);
			},
		);
		instance.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.KeyY, () => {
			instance.trigger('keyboard', 'redo', null);
		});
		instance.addAction({
			id: 'linkrs-run-selection',
			label: t('common.runSelectionAtCursor'),
			contextMenuGroupId: 'navigation',
			contextMenuOrder: 1.5,
			run: () => {
				onExecute?.(resolveExecutionText(instance));
			},
		});
	}

	function parseHeightPx(raw: string): number {
		if (raw.endsWith('px')) return Number.parseFloat(raw) || 160;
		if (raw.endsWith('rem')) return (Number.parseFloat(raw) || 10) * 16;
		return 160;
	}

	function onResizeMove(event: PointerEvent) {
		const next = Math.min(
			600,
			Math.max(80, dragStartHeight + event.clientY - dragStartY),
		);
		currentHeight = `${next}px`;
	}

	function onResizeEnd() {
		window.removeEventListener('pointermove', onResizeMove);
		window.removeEventListener('pointerup', onResizeEnd);
		window.removeEventListener('pointercancel', onResizeEnd);
		document.body.style.userSelect = '';
	}

	function onResizeStart(event: PointerEvent) {
		event.preventDefault();
		dragStartY = event.clientY;
		dragStartHeight = parseHeightPx(currentHeight);
		// Dragging a splitter must not select the editor text underneath.
		document.body.style.userSelect = 'none';
		window.addEventListener('pointermove', onResizeMove);
		window.addEventListener('pointerup', onResizeEnd, { once: true });
		window.addEventListener('pointercancel', onResizeEnd, { once: true });
	}

	/**
	 * Define the editor themes once. Schema tokens (tag/edge/field) get their
	 * own colours, mirroring the light/dark surfaces of the rest of the app.
	 */
	function defineTheme(monaco: typeof Monaco) {
		monaco.editor.defineTheme('linkrs-light', {
			base: 'vs',
			inherit: true,
			rules: [
				{ token: 'comment', foreground: '6B7280' },
				{ token: 'tag', foreground: 'B45309' },
				{ token: 'edge', foreground: '047857' },
				{ token: 'field', foreground: 'C2410C' },
				{ token: 'property', foreground: 'C2410C' },
				{ token: 'function', foreground: '008080' },
				{ token: 'keyword', foreground: '7C3AED' },
			],
			colors: {},
		});
		monaco.editor.defineTheme('linkrs-dark', {
			base: 'vs-dark',
			inherit: true,
			rules: [
				{ token: 'comment', foreground: '9CA3AF' },
				{ token: 'tag', foreground: 'FBBF24' },
				{ token: 'edge', foreground: '34D399' },
				{ token: 'field', foreground: 'FB923C' },
				{ token: 'property', foreground: 'FB923C' },
				{ token: 'function', foreground: '3DC9B0' },
				{ token: 'keyword', foreground: 'C4B5FD' },
			],
			colors: {},
		});
	}

	$effect(() => {
		if (containerEl && !editor) {
			void initEditor();
		}
	});

	$effect(() => {
		if (monacoRef && editor) {
			monacoRef.editor.setTheme(isDark ? 'linkrs-dark' : 'linkrs-light');
		}
	});

	// Refresh highlighting whenever the schema store changes.
	$effect(() => {
		const snapshot = $schemaStore;
		if (!monacoRef || !editor) return;
		updateSchemaHighlighting(monacoRef, {
			tags: snapshot.tags,
			edgeTypes: snapshot.edgeTypes,
		});
	});

	$effect(() => {
		const next = value;
		if (!editor || applyingExternalValue) return;
		if (editor.getValue() !== next) {
			editor.setValue(next ?? '');
		}
	});

	onDestroy(() => {
		window.removeEventListener('pointermove', onResizeMove);
		window.removeEventListener('pointerup', onResizeEnd);
		window.removeEventListener('pointercancel', onResizeEnd);
		document.body.style.userSelect = '';
		completionsDisposable?.dispose();
		historyDisposable?.dispose();
		editor?.dispose();
		editor = null;
	});
</script>

<div class="w-full border border-line rounded-md overflow-hidden">
	<div
		class="w-full overflow-hidden"
		style="height: {currentHeight};"
		bind:this={containerEl}
	></div>
	<!-- svelte-ignore a11y_no_static_element_interactions -->
	<div
		class="h-2 cursor-row-resize bg-secondary hover:bg-hover flex items-center justify-center"
		onpointerdown={onResizeStart}
	>
		<div class="w-8 h-0.5 bg-edge rounded-sm"></div>
	</div>
</div>
