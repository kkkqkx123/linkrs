<script lang="ts">
	let {
		class: className = '',
		width = '100%',
		height = '1rem',
		radius = 'md',
	}: {
		class?: string;
		width?: string;
		height?: string;
		radius?: 'sm' | 'md' | 'lg' | 'full';
	} = $props();

	const roundMap: Record<string, string> = {
		sm: 'rounded-sm',
		md: 'rounded-md',
		lg: 'rounded-lg',
		full: 'rounded-full',
	};
</script>

<div
	class="animate-pulse bg-line {roundMap[radius]} {className}"
	style="width: {width}; height: {height}"
></div>
