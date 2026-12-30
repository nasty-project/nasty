<script lang="ts">
	import type { DashboardDensity } from '$lib/dashboard.svelte';
	import type { NetIfStats } from '$lib/types';
	import { formatBytes } from '$lib/format';
	import { Card, CardContent, CardHeader, CardTitle } from '$lib/components/ui/card';
	import IoChart from '$lib/components/io-chart.svelte';

	type Rate = { rxRate: number; txRate: number };
	type Sample = { time: Date; in: number; out: number };
	let { interfaces, rates, samples, density }: {
		interfaces: NetIfStats[];
		rates: Map<string, Rate>;
		samples: Map<string, Sample[]>;
		density: DashboardDensity;
	} = $props();

	// Container/VM plumbing links (veth pairs, VM taps, Docker bridges) are
	// hidden unless asked for: on a Docker-heavy host they outnumber the
	// real interfaces and reshuffle as containers restart (#1128).
	let showGuest = $state(false);
	const guestCount = $derived(interfaces.filter((iface) => iface.guest_link).length);
	const shown = $derived(
		interfaces
			.filter((iface) => showGuest || !iface.guest_link)
			.sort((a, b) => a.name.localeCompare(b.name))
	);

	function ipv4(addresses: string[]): string[] {
		return addresses.filter((address) => !address.includes(':'));
	}
</script>

<Card class="h-full">
	<CardHeader class="flex flex-row items-center justify-between gap-2 space-y-0 {density === 'compact' ? 'px-4 py-2.5' : 'pb-2'}"><CardTitle class="text-xs uppercase tracking-wide text-muted-foreground">Network</CardTitle>{#if guestCount > 0}<button type="button" class="text-xs text-muted-foreground hover:text-foreground" aria-pressed={showGuest} onclick={() => (showGuest = !showGuest)}>{showGuest ? 'Hide' : 'Show'} {guestCount} container/VM link{guestCount === 1 ? '' : 's'}</button>{/if}</CardHeader>
	<CardContent class={density === 'compact' ? 'px-4 pb-3' : ''}>
		{#if shown.length === 0}
			<p class="text-sm text-muted-foreground">No network interfaces reported.</p>
		{:else}
			<div class="divide-y divide-border">
				{#each shown as iface (iface.name)}
					{const rate = $derived(rates.get(iface.name))}
					{const addresses = $derived(ipv4(iface.addresses))}
					<div class={density === 'compact' ? 'py-2 first:pt-0 last:pb-0' : 'py-2.5 first:pt-0 last:pb-0'}>
						<div class="mb-1.5 flex flex-wrap items-center gap-2"><span class="text-sm font-semibold">{iface.name}</span><span class="h-2 w-2 rounded-full {iface.up ? 'bg-emerald-400' : 'bg-red-400'}"></span><span class="sr-only">{iface.up ? 'up' : 'down'}</span>{#if iface.speed_mbps}<span class="text-xs text-muted-foreground">{iface.speed_mbps >= 1000 ? `${iface.speed_mbps / 1000}G` : `${iface.speed_mbps}M`}</span>{/if}{#if addresses.length > 0}<span class="ml-auto font-mono text-xs">{addresses.join(', ')}</span>{/if}</div>
						<div class="mb-2 flex gap-5 text-xs"><span><b class="text-muted-foreground">RX</b> <span class="tabular-nums font-semibold">{rate ? `${formatBytes(rate.rxRate)}/s` : '-'}</span></span><span><b class="text-muted-foreground">TX</b> <span class="tabular-nums font-semibold">{rate ? `${formatBytes(rate.txRate)}/s` : '-'}</span></span><span class="ml-auto tabular-nums text-muted-foreground">{formatBytes(iface.rx_bytes + iface.tx_bytes)} total</span></div>
						<IoChart samples={samples.get(iface.name) ?? []} inLabel="RX" outLabel="TX" inColor="var(--chart-2)" outColor="var(--chart-1)" ariaLabel={`${iface.name} network throughput history`} />
					</div>
				{/each}
			</div>
		{/if}
	</CardContent>
</Card>
