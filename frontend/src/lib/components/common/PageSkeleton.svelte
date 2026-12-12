<script lang="ts">
	import Skeleton from './Skeleton.svelte';
</script>

<div class="ui-page animate-fade-in">
	<!-- Header skeleton -->
	<div class="ui-card px-6 py-4">
		<Skeleton width="120px" height="1.25rem" radius="md" />
	</div>

	<!-- Content skeleton -->
	<div class="flex-1 ui-card p-6">
		<div class="space-y-4">
			<div class="flex gap-4">
				<Skeleton width="80px" height="2rem" radius="md" />
				<Skeleton width="80px" height="2rem" radius="md" />
				<Skeleton width="80px" height="2rem" radius="md" />
			</div>
			<div class="space-y-3 mt-6">
				{#each { length: 5 }, i (i)}
					<div class="flex gap-4">
						<Skeleton class="flex-1" height="0.75rem" radius="sm" />
						<Skeleton width="60%" height="0.75rem" radius="sm" />
						<Skeleton width="30%" height="0.75rem" radius="sm" />
					</div>
				{/each}
			</div>
		</div>
	</div>
</div>
