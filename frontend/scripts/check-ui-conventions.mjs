#!/usr/bin/env node
/**
 * Enforces the UI conventions that the shared component layer relies on.
 *
 * The design tokens keep colours and metrics in sync, but nothing stops a
 * component from hand-rolling a lookalike: a fourth corner radius, an
 * off-ladder font size, a `ui-*` class that was never defined, or a modal
 * overlay that bypasses the shared shell. Those are the drifts that make two
 * screens disagree, so they are checked here instead of in review.
 */
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';

const frontend = fileURLToPath(new URL('..', import.meta.url));
const srcDir = join(frontend, 'src');
const cssPath = join(srcDir, 'app.css');

// Paraglide emits translated message modules into src/lib/paraglide (ignored
// by git), so the generated tree is not hand-written source and is skipped by
// every source scan below.
const GENERATED_DIRS = new Set([join(frontend, 'src', 'lib', 'paraglide')]);

function walk(dir) {
	const out = [];
	for (const entry of readdirSync(dir)) {
		const full = join(dir, entry);
		if (GENERATED_DIRS.has(full)) continue;
		if (statSync(full).isDirectory()) out.push(...walk(full));
		else if (entry.endsWith('.svelte')) out.push(full);
	}
	return out;
}

/** Source files whose text must stay English (comments included). */
function walkSources(dir) {
	const exts = ['.svelte', '.ts', '.mjs', '.css'];
	const out = [];
	for (const entry of readdirSync(dir)) {
		const full = join(dir, entry);
		if (GENERATED_DIRS.has(full)) continue;
		if (statSync(full).isDirectory()) out.push(...walkSources(full));
		else if (exts.some((ext) => entry.endsWith(ext))) out.push(full);
	}
	return out;
}

const files = walk(srcDir);
const css = readFileSync(cssPath, 'utf8');

/* ---------------------------------------------------------------- classes -- */

/** Component classes declared in the stylesheet (`@layer components`). */
function declaredUiClasses() {
	const layer = css.slice(css.indexOf('@layer components'));
	const names = new Set();
	for (const match of layer.matchAll(/\.(ui-[a-z0-9-]+)/g)) names.add(match[1]);
	return names;
}

const declared = declaredUiClasses();
const used = new Set();
for (const file of files) {
	const text = readFileSync(file, 'utf8');
	for (const match of text.matchAll(/\bui-[a-z0-9-]+/g)) used.add(match[0]);
}

const problems = [];

for (const name of used) {
	if (!declared.has(name))
		problems.push(
			`undefined class "${name}" (used but not declared in app.css)`,
		);
}
for (const name of declared) {
	if (!used.has(name))
		problems.push(`unused class "${name}" (declared but never used)`);
}

/* ---------------------------------------------------------------- radius --- */

// Three tiers plus the round/pill exceptions; anything else is unapproved.
const RADIUS = /^(xs|sm|md|lg)$/;
const RADIUS_EXCEPTIONS = new Set(['rounded-full', 'rounded-none']);

/* ------------------------------------------------------------------ type --- */

const TEXT_SIZE = /^(xs|sm|base|headline)$/;

/* ------------------------------------------------------------------ files -- */

// Chrome that renders the one mask + panel pattern. Every other component
// renders dialogs through Modal/Drawer so focus, mask and header stay equal.
const OVERLAY_OWNERS = new Set([
	'lib/components/common/Modal.svelte',
	'lib/components/common/Drawer.svelte',
	'lib/components/common/CommandPalette.svelte',
]);

// xl marks the canvas split point (two-pane layouts) and is owned by the
// data-browser page plus its side statistics panel; see the breakpoint
// semantics in docs/plan/frontend-breakpoint-semantics.md.
const CANVAS_SPLIT_FILES = new Set([
	'routes/(app)/data-browser/+page.svelte',
	'lib/components/business/dataBrowser/StatisticsPanel.svelte',
]);

const HEX = /#[0-9a-fA-F]{3,8}\b/;
const ALLOWED_CSS_COLOURS = new Set(['#fff', '#ffffff']);
// Shimmer highlights are a white sheen over any surface, not a theme colour.
const ALLOWED_RGBA = /rgba\(\s*255,\s*255,\s*255,/;

for (const file of files) {
	const rel = relative(srcDir, file);
	const text = readFileSync(file, 'utf8');
	const lines = text.split('\n');

	lines.forEach((line, index) => {
		const where = `${rel}:${index + 1}`;
		if (line.includes('fixed inset-0') && !OVERLAY_OWNERS.has(rel)) {
			problems.push(
				`${where}: hand-rolled overlay — render through Modal or Drawer`,
			);
		}
		// Only utility tokens inside class attributes are styling decisions;
		// component props such as `rounded="md"` are part of a component API.
		// `class:name` directives count as classes too, otherwise a conditional
		// `class:ui-btn` would slip past every rule below.
		const classes = [
			...line.matchAll(/class="([^"]*)"/g),
			...line.matchAll(/\bclass:([a-zA-Z0-9_:-]+)/g),
		]
			.map((m) => m[1])
			.join(' ');
		if (classes === '') return;

		for (const match of classes.matchAll(/\brounded(-[a-z0-9[\]]+)?\b/g)) {
			const token = match[0];
			if (RADIUS_EXCEPTIONS.has(token)) continue;
			if (token === 'rounded') {
				problems.push(
					`${where}: bare "rounded" — pick rounded-sm/md/lg (tokens live in @theme)`,
				);
				continue;
			}
			const tier = token.slice('rounded-'.length);
			if (!RADIUS.test(tier))
				problems.push(`${where}: "${token}" is outside the xs/sm/md/lg ladder`);
		}

		for (const match of classes.matchAll(
			/\btext-(xs|sm|base|headline|lg|xl|2xl|3xl|[4-9]xl)\b/g,
		)) {
			if (!TEXT_SIZE.test(match[1])) {
				problems.push(
					`${where}: "${match[0]}" is outside the xs/sm/base/headline ladder`,
				);
			}
		}

		if (/\binline-block w-[\d.]+ h-[\d.]+ rounded-full/.test(classes)) {
			problems.push(
				`${where}: hand-rolled status dot — use .ui-dot with a tone`,
			);
		}

		// A button's size comes from the shared control tiers; a text utility
		// on top of it silently forks a fourth size.
		if (
			/\bui-btn\b/.test(classes) &&
			/\btext-(xs|sm|base|headline)\b/.test(classes)
		) {
			problems.push(
				`${where}: text-* utility on a ui-btn — pick ui-btn-sm / ui-btn-xs`,
			);
		}

		// Spacing follows the 4px Tailwind step; half steps (gap-1.5, py-2.5,
		// ...) fall between the tiers of the --size ladder and fork a second one.
		for (const match of classes.matchAll(
			/\b(gap|m|mt|mb|mx|my|p|pt|pb|px|py)-\d+\.5\b/g,
		)) {
			problems.push(
				`${where}: half-step spacing "${match[0]}" — snap to the 4px tier (1.5→2, 2.5→2, 0.5→1)`,
			);
		}

		// Breakpoint semantics: grid column upgrades happen at md only; xl is
		// reserved for the canvas split of the data browser (side statistics
		// panel and the sticky first column in app.css).
		for (const match of classes.matchAll(/\b(sm|lg):grid-cols-\d+/g)) {
			problems.push(
				`${where}: "${match[0]}" — grid column upgrades use md: only`,
			);
		}
		for (const match of classes.matchAll(/\bxl:grid-cols-\d+/g)) {
			if (!CANVAS_SPLIT_FILES.has(rel))
				problems.push(
					`${where}: "${match[0]}" — xl grid changes are reserved for the data-browser canvas split`,
				);
		}
		if (/\bxl:/.test(classes) && !CANVAS_SPLIT_FILES.has(rel)) {
			problems.push(
				`${where}: xl: is reserved for the data-browser canvas split (md=grid/density, lg=header chrome, xl=canvas)`,
			);
		}

		// Overlay stacking is owned by the z ladder; arbitrary values drift
		// above (or below) dialogs and toasts without anyone noticing.
		for (const match of classes.matchAll(/\bz-\[[^\]]+\]/g)) {
			problems.push(
				`${where}: "${match[0]}" is outside the z ladder (z-10/20/40/50)`,
			);
		}

		// A fixed rem width does not shrink on a narrow window. Panels pick a
		// size tier or clamp against the viewport instead.
		for (const match of classes.matchAll(/\bw-\[\d+(?:\.\d+)?rem\]/g)) {
			problems.push(
				`${where}: "${match[0]}" is a fixed width — use a size tier or clamp to the viewport`,
			);
		}

		// Toolbar controls size themselves through `.ui-toolbar`'s scope rule; a
		// width utility silently overrides it and breaks the wrapping layout.
		if (
			/\bui-input\b/.test(classes) &&
			/(?<![\w-])w-(?:\d|\[)/.test(classes)
		) {
			problems.push(
				`${where}: width utility on a ui-input — let .ui-toolbar size the control`,
			);
		}
	});
}

/* ------------------------------------------------------------------- text -- */

// Two `t()` calls in a row render as one sentence with no separators, which no
// translator can reorder or inflect. The pair belongs in one message key.
for (const file of files) {
	const rel = relative(srcDir, file).replace(/\\/g, '/');
	const text = readFileSync(file, 'utf8');
	for (const match of text.matchAll(
		/\{t\('([^']+)'\)\}\s*\{t\('([^']+)'\)\}/g,
	)) {
		problems.push(
			`${rel}: adjacent t('${match[1]}') and t('${match[2]}') — merge into one message key`,
		);
	}
}

/* ---------------------------------------------------------------- english -- */

// Source stays English: user-visible strings go through the catalogue and
// comments are read by everyone.
const CJK = /[\u3000-\u303f\u4e00-\u9fff\uff00-\uffef]/;
for (const file of walkSources(srcDir)) {
	const rel = relative(srcDir, file).replace(/\\/g, '/');
	const lines = readFileSync(file, 'utf8').split('\n');
	lines.forEach((line, index) => {
		if (CJK.test(line))
			problems.push(`${rel}:${index + 1}: non-English text — move it to messages/`);
	});
}

/* ------------------------------------------------------------------ pages -- */

// Every app page renders inside one of the two page frames; without it the
// title row, vertical rhythm and scroll container differ from screen to screen.
const PAGE_FRAMES = /\bui-page(-doc)?\b/;

// The frame a route picks must agree with the layout mode in the navigation
// config: canvas routes render .ui-page, doc routes .ui-page-doc.
const navigationSource = readFileSync(
	join(srcDir, 'lib', 'config', 'navigation.ts'),
	'utf8',
);
const keyMatches = [...navigationSource.matchAll(/key:\s*'(\/[^']*)'/g)];
const canvasRoutes = new Set();
keyMatches.forEach((match, index) => {
	const end =
		index + 1 < keyMatches.length
			? keyMatches[index + 1].index
			: navigationSource.length;
	if (navigationSource.slice(match.index, end).includes("layout: 'canvas'"))
		canvasRoutes.add(match[1]);
});

for (const file of files) {
	const rel = relative(srcDir, file).replace(/\\/g, '/');
	if (!rel.startsWith('routes/(app)/') || !rel.endsWith('+page.svelte'))
		continue;
	const frame = readFileSync(file, 'utf8').match(PAGE_FRAMES);
	if (!frame) {
		problems.push(
			`${rel}: no page frame — wrap the content in ui-page or ui-page-doc`,
		);
		continue;
	}
	const isCanvas = frame[0] === 'ui-page';
	if (rel === 'routes/(app)/+page.svelte') continue;
	const routePath =
		'/' + rel.slice('routes/(app)/'.length).split('/')[0];
	if (!canvasRoutes.has(routePath) && isCanvas) {
		problems.push(
			`${rel}: ui-page frame but route "${routePath}" is not layout: 'canvas' in navigation.ts`,
		);
	}
	if (canvasRoutes.has(routePath) && !isCanvas) {
		problems.push(
			`${rel}: ui-page-doc frame but route "${routePath}" is layout: 'canvas' in navigation.ts`,
		);
	}
}

/* ----------------------------------------------------------------- tables -- */

// A table outside a scrolling frame cannot scroll on a narrow window, so its
// columns get squeezed until the cells wrap mid-word.
for (const file of files) {
	const text = readFileSync(file, 'utf8');
	if (text.includes('<table') && !text.includes('ui-table-frame')) {
		problems.push(
			`${relative(srcDir, file).replace(/\\/g, '/')}: <table> is outside a scrolling frame — wrap it in .ui-table-frame`,
		);
	}
}

/* -------------------------------------------------------------- app.css ---- */

const layered = css.slice(css.indexOf('@layer base'));
layered.split('\n').forEach((line, index) => {
	const hex = line.match(HEX);
	if (hex && !ALLOWED_CSS_COLOURS.has(hex[0].toLowerCase())) {
		problems.push(
			`app.css (layer section) line ${index + 1}: literal colour "${hex[0]}" — use a token`,
		);
	}
	const rgba = line.match(/rgba?\(/);
	if (
		rgba &&
		!ALLOWED_RGBA.test(line) &&
		!line.includes('--focus-ring') &&
		!line.includes('--shadow')
	) {
		problems.push(
			`app.css (layer section) line ${index + 1}: literal rgba() colour — use color-mix over a token`,
		);
	}
});

/* ------------------------------------------------------------------ report - */

if (problems.length > 0) {
	console.error(`ui convention check failed (${problems.length} problem(s)):`);
	for (const problem of problems) console.error(`  ${problem}`);
	process.exit(1);
}

console.log(
	`ui convention check passed: ${declared.size} component classes, ${files.length} components, ${problems.length} problems`,
);
