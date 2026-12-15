/**
 * Focus and scroll ownership for the overlay shells (`Modal`, `Drawer`,
 * `CommandPalette`).
 *
 * Mounting an overlay locks background scrolling, moves focus inside the panel
 * and keeps Tab inside it; unmounting releases the lock and returns focus to
 * the element that opened the overlay. A per-overlay action keeps the nesting
 * rules in one place: dialogs opened from dialogs release in LIFO order.
 */
const FOCUSABLE = [
	'a[href]',
	'button:not([disabled])',
	'input:not([disabled])',
	'select:not([disabled])',
	'textarea:not([disabled])',
	'[tabindex]:not([tabindex="-1"])',
].join(',');

let scrollLocks = 0;
let previousOverflow = '';

function lockScroll(): void {
	if (scrollLocks === 0) {
		previousOverflow = document.body.style.overflow;
		document.body.style.overflow = 'hidden';
	}
	scrollLocks += 1;
}

function unlockScroll(): void {
	if (scrollLocks === 0) return;
	scrollLocks -= 1;
	if (scrollLocks === 0) document.body.style.overflow = previousOverflow;
}

function focusablesIn(panel: HTMLElement): HTMLElement[] {
	return Array.from(panel.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(
		(element) => element.offsetParent !== null,
	);
}

/** Cycle Tab / Shift+Tab inside the panel; no focusables leaves focus on it. */
function trapFocus(panel: HTMLElement): () => void {
	function onKeydown(event: KeyboardEvent): void {
		if (event.key !== 'Tab') return;
		const items = focusablesIn(panel);
		if (items.length === 0) {
			event.preventDefault();
			panel.focus();
			return;
		}
		const first = items[0];
		const last = items[items.length - 1];
		const current = document.activeElement;
		const outside = !(current instanceof Node) || !panel.contains(current);
		if (event.shiftKey && (current === first || outside)) {
			event.preventDefault();
			last.focus();
		} else if (!event.shiftKey && (current === last || outside)) {
			event.preventDefault();
			first.focus();
		}
	}

	document.addEventListener('keydown', onKeydown, true);
	return () => document.removeEventListener('keydown', onKeydown, true);
}

/** Overlay lifecycle action; apply to the panel element of an open overlay. */
export function overlay(panel: HTMLElement): { destroy: () => void } {
	const restoreTarget =
		document.activeElement instanceof HTMLElement
			? document.activeElement
			: null;
	lockScroll();
	const releaseTrap = trapFocus(panel);
	const first = focusablesIn(panel)[0];
	requestAnimationFrame(() => (first ?? panel).focus());

	return {
		destroy() {
			releaseTrap();
			unlockScroll();
			restoreTarget?.focus();
		},
	};
}
