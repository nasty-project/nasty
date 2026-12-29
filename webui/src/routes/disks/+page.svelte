<script lang="ts">
	import { onMount, onDestroy } from 'svelte';
	import { getClient } from '$lib/client';
	import { hasRootEquivalentAccess } from '$lib/access';
	import { formatBytes } from '$lib/format';
	import { formatTemp } from '$lib/temperature.svelte';
	import { withToast } from '$lib/toast.svelte';
	import { confirm } from '$lib/confirm.svelte';
	import type { AuthMe, BlockDevice, DiskPreparation, DiskHealth, ProtocolStatus, SmartAttribute } from '$lib/types';
	import { ataAttributeMetadata } from '$lib/smart_attribute_metadata';
	import { Button } from '$lib/components/ui/button';
	import { Badge } from '$lib/components/ui/badge';
	import { Card, CardContent } from '$lib/components/ui/card';

	type DisksTab = 'devices' | 'smart' | 'topology';

	let activeTab: DisksTab = $state('devices');
	let blockDevices: BlockDevice[] = $state([]);
	let disks: DiskHealth[] = $state([]);
	let smartProtocol: ProtocolStatus | null = $state(null);
	let loading = $state(true);
	let expandedDisk = $state<string | null>(null);
	let isVirtual = $state(false);
	let pollInterval: ReturnType<typeof setInterval> | null = null;
	let schedulerValues = $state<Record<string, string>>({});
	let schedulerPending = $state<Record<string, boolean>>({});
	/** Timeout being applied per disk, as the select's value. */
	let spindownPending = $state<Record<string, string>>({});
	let wipePending = $state<Record<string, boolean>>({});
	let hasRootAccess = $state(false);

	const client = getClient();

	onMount(async () => {
		await Promise.all([loadBlockDevices(), loadSmartProtocol(), loadVmStatus(), loadIdentity()]);
		loading = false;
		pollInterval = setInterval(refresh, 30000);
	});

	onDestroy(() => {
		if (pollInterval) clearInterval(pollInterval);
		for (const timer of Object.values(locateTimers)) clearInterval(timer);
	});

	async function loadBlockDevices() {
		await withToast(async () => {
			const fresh = await client.call<BlockDevice[]>('device.list');
			blockDevices = fresh;
			const nextValues = Object.fromEntries(
				fresh
					.filter((dev) => dev.io_scheduler)
					.map((dev) => [dev.path, dev.io_scheduler?.configured ?? ''])
			);
			for (const dev of fresh) {
				if (dev.io_scheduler && schedulerPending[dev.path]) {
					nextValues[dev.path] = schedulerValues[dev.path] ?? '';
				}
			}
			schedulerValues = nextValues;
		});
	}

	async function loadIdentity() {
		try {
			const identity = await client.call<AuthMe>('auth.me');
			hasRootAccess = hasRootEquivalentAccess(identity.role, identity.scoped);
		} catch {
			hasRootAccess = false;
		}
	}

	async function loadVmStatus() {
		try {
			const info = await client.call<{ is_virtual: boolean }>('system.info');
			isVirtual = info.is_virtual;
		} catch { /* ignore */ }
	}

	async function loadSmartProtocol() {
		await withToast(async () => {
			const protocols = await client.call<ProtocolStatus[]>('service.protocol.list');
			smartProtocol = protocols.find(p => p.name === 'smart') ?? null;
			if (smartProtocol?.enabled) await loadSmartDisks();
		});
	}

	async function loadSmartDisks() {
		await withToast(async () => {
			disks = await client.call<DiskHealth[]>('system.disks');
		});
	}

	async function refresh() {
		await loadBlockDevices();
		if (smartProtocol?.enabled) await loadSmartDisks();
	}

	async function toggleSmart() {
		if (!smartProtocol) return;
		const action = smartProtocol.enabled ? 'disable' : 'enable';
		const ok = await withToast(
			() => client.call(`service.protocol.${action}`, { name: 'smart' }),
			`SMART monitoring ${smartProtocol.enabled ? 'disabled' : 'enabled'}`
		);
		if (ok !== undefined) {
			await loadSmartProtocol();
			if (!smartProtocol?.enabled) disks = [];
		}
	}

	async function wipe(dev: BlockDevice) {
		if (wipePending[dev.path]) return;
		wipePending[dev.path] = true;
		let attempted = false;
		try {
			const fresh = await withToast(() => client.call<BlockDevice[]>('device.list'));
			if (!fresh) return;
			const current = fresh.find(device => device.path === dev.path);
			if (!current || current.in_use || current.dev_type !== dev.dev_type) {
				blockDevices = fresh;
				return;
			}
			const expected = dev.dev_type === 'disk'
				? await withToast(() => client.call<DiskPreparation[]>('device.prepare.inspect', { paths: [dev.path] }))
				: undefined;
			if (dev.dev_type === 'disk' && !expected?.[0]) return;
			const identity = [current.path, current.model, current.serial && `SN ${current.serial}`, formatBytes(current.size_bytes)].filter(Boolean).join(' · ');
			const partitions = expected?.[0].children.map(([path, , fsType]) => `${path}${fsType ? ` (${fsType})` : ''}`).join(', ');
			const description = dev.dev_type === 'disk'
				? `${identity}\nAffected partitions: ${partitions || 'none'}\n\nThis removes all partitions and filesystem signatures, making existing data inaccessible. This is not a secure erase.`
				: `Clear filesystem signatures on ${dev.path}? The partition itself remains; this is not a secure erase.`;
			if (!await confirm(dev.dev_type === 'disk' ? 'Wipe disk?' : 'Clear filesystem signatures?', description, { confirmLabel: dev.dev_type === 'disk' ? 'Wipe disk' : 'Clear signatures' })) return;
			attempted = true;
			await withToast(
				() => client.call('device.wipe', { path: dev.path, expected: expected?.[0] }),
				`${dev.path} prepared`
			);
		} finally {
			delete wipePending[dev.path];
			if (attempted) await loadBlockDevices();
		}
	}

	// Manual media override (#552): for VMs where lsblk's rotational
	// bit is wrong. 'auto' clears the override without changing interface.
	async function setDiskType(dev: BlockDevice, deviceClass: string) {
		const ok = await withToast(
			() => client.call('device.set_type', { path: dev.path, device_class: deviceClass }),
			deviceClass === 'auto'
				? `${dev.path} type reset to auto-detect`
				: `${dev.path} type set to ${deviceClass.toUpperCase()}`
		);
		if (ok !== undefined) await loadBlockDevices();
	}

	async function setIoScheduler(dev: BlockDevice, scheduler: string) {
		const previous = schedulerValues[dev.path] ?? dev.io_scheduler?.configured ?? '';
		schedulerValues[dev.path] = scheduler;
		schedulerPending[dev.path] = true;
		try {
			const ok = await withToast(
				() => client.call('device.set_io_scheduler', {
					path: dev.path,
					scheduler: scheduler || null,
				}),
				scheduler
					? `${dev.path} I/O scheduler set to ${scheduler}`
					: `${dev.path} I/O scheduler is no longer managed; the active scheduler was left unchanged`
			);
			if (ok === undefined) {
				schedulerValues[dev.path] = previous;
			}
		} finally {
			delete schedulerPending[dev.path];
			await loadBlockDevices();
		}
	}

	const SPINDOWN_OPTIONS = [
		{ minutes: 10, label: '10 min' },
		{ minutes: 20, label: '20 min' },
		{ minutes: 30, label: '30 min' },
		{ minutes: 60, label: '1 hour' },
		{ minutes: 120, label: '2 hours' },
		{ minutes: 300, label: '5 hours' },
	];

	async function setSpindown(dev: BlockDevice, value: string) {
		spindownPending[dev.path] = value;
		const label = SPINDOWN_OPTIONS.find((option) => String(option.minutes) === value)?.label;
		try {
			await withToast(
				() => client.call('device.set_spindown', {
					path: dev.path,
					timeout_minutes: value ? Number(value) : null,
				}),
				label
					? `${dev.path} spins down after ${label} idle`
					: `${dev.path} spin-down turned off`
			);
			await loadBlockDevices();
		} finally {
			delete spindownPending[dev.path];
		}
	}

	// Human note about how durable an override on this disk is.
	function idKindNote(kind: string | undefined): string {
		if (kind === 'hardware') return 'Anchored to a stable hardware ID — survives reboots and disk re-slotting.';
		if (kind === 'slot') return 'Anchored to the disk\'s bus slot (no hardware ID on this disk) — survives reboots, but re-applies if you move the disk to another controller/slot in the VM.';
		return 'No stable ID on this disk — the override is tied to the /dev name and may not survive a reboot.';
	}

	function formatHours(hours: number): string {
		const days = Math.floor(hours / 24);
		const years = Math.floor(days / 365);
		if (years > 0) return `${years}y ${days % 365}d`;
		if (days > 0) return `${days}d ${hours % 24}h`;
		return `${hours}h`;
	}

	// NVMe "data units" are 1000 × 512-byte LBAs per spec (512,000 bytes
	// per unit). Most consumer drives still report in this fixed unit
	// regardless of formatted_lba_size, so the multiplication is safe.
	const NVME_DATA_UNIT_BYTES = 512_000;
	function formatNvmeDataUnits(units: number): string {
		return formatBytes(units * NVME_DATA_UNIT_BYTES);
	}

	function formatMinutes(minutes: number): string {
		if (minutes === 0) return '0';
		const days = Math.floor(minutes / 1440);
		const hours = Math.floor((minutes % 1440) / 60);
		if (days > 0) return `${days}d ${hours}h`;
		if (hours > 0) return `${hours}h ${minutes % 60}m`;
		return `${minutes}m`;
	}

	function deviceClassBadge(cls: string): string {
		switch (cls) {
			case 'nvme': return 'bg-purple-950 text-purple-400';
			case 'ssd': return 'bg-blue-950 text-blue-400';
			case 'mmc': return 'bg-amber-950 text-amber-400';
			case 'hdd': return 'bg-emerald-950 text-emerald-400';
			default: return 'bg-secondary text-muted-foreground';
		}
	}

	// "Critical" attribute flagging comes from `ATA_ATTRIBUTE_METADATA`
	// — Scrutiny's table backed by Backblaze drive-stats failure-rate
	// analysis. Helium_Level (id 22) is deliberately NOT in the set
	// despite being failure-relevant: helium drift is gradual and
	// detectable months ahead, and the dedicated Helium tile in the
	// ATA panel does threshold-aware coloring; the row-highlight here
	// is reserved for the attributes Backblaze's data shows are
	// statistical predictors of imminent failure.

	// A small subset of SMART attribute IDs we surface as ATA-panel
	// tiles. The numbers are vendor-stable enough that picking by ID
	// rather than scraping by name avoids vendor naming drift
	// ("Reallocated_Sector_Ct" vs "Reallocated Sector Count" vs ...).
	const ATA_TILE_IDS = {
		reallocated: 5,
		spinRetry: 10,
		helium: 22,
		pendingSector: 197,
		offlineUncorrectable: 198,
		crcErrors: 199,
	} as const;

	function findAttr(disk: DiskHealth, id: number): SmartAttribute | undefined {
		return disk.attributes.find(a => a.id === id);
	}

	function smartFor(dev: BlockDevice): DiskHealth | undefined {
		// Drives tunneled through a RAID controller share its block path.
		return disks.find(d => d.device === dev.path && !d.transport);
	}

	// Identity for expand/collapse and Svelte keying. A block-device path
	// is no longer unique because RAID-tunneled drives share /dev/sda;
	// the (device, transport) pair is the physical-drive key.
	function diskKey(d: DiskHealth): string {
		return d.transport ? `${d.device}@${d.transport}` : d.device;
	}

	// Display label matching smartctl's own `info_name` convention so
	// operators see the same string they'd see running smartctl by hand.
	function diskLabel(d: DiskHealth): string {
		return d.transport ? `${d.device} [${d.transport}]` : d.device;
	}

	// SES enclosure bay (#374), e.g. "Enc 0:0:8:0 · Slot 5". Falls back to
	// the bay's sysfs name when the enclosure reports no slot number.
	function bayLabel(d: DiskHealth): string | null {
		if (!d.enclosure_id) return null;
		const bay = d.slot_number != null ? `Slot ${d.slot_number}` : (d.enclosure_component ?? '?');
		return `Enc ${d.enclosure_id} · ${bay}`;
	}

	// Seconds left on each drive's locate LED, keyed by diskKey. The engine
	// turns the LED off by itself after 30 s; this only drives the button.
	const LOCATE_SECONDS = 30;
	let locating = $state<Record<string, number>>({});
	const locateTimers: Record<string, ReturnType<typeof setInterval>> = {};

	function stopLocateCountdown(key: string) {
		clearInterval(locateTimers[key]);
		delete locateTimers[key];
		delete locating[key];
	}

	async function locate(disk: DiskHealth, enabled: boolean) {
		if (!disk.enclosure_id || !disk.enclosure_component) return;
		const key = diskKey(disk);
		const done = await withToast(
			() =>
				client.call('system.disk.locate', {
					enclosure_id: disk.enclosure_id,
					component: disk.enclosure_component,
					enabled
				}),
			enabled ? `Locate LED blinking on ${bayLabel(disk)} for ${LOCATE_SECONDS}s` : 'Locate LED off'
		);
		if (done === undefined) return;
		stopLocateCountdown(key);
		if (!enabled) return;
		locating[key] = LOCATE_SECONDS;
		locateTimers[key] = setInterval(() => {
			locating[key] -= 1;
			if (locating[key] <= 0) stopLocateCountdown(key);
		}, 1000);
	}

	// Within a controller, drives in an enclosure come first, in bay order.
	function byBay(a: DiskHealth, b: DiskHealth): number {
		if (!a.enclosure_id || !b.enclosure_id) return Number(!a.enclosure_id) - Number(!b.enclosure_id);
		return (
			a.enclosure_id.localeCompare(b.enclosure_id) ||
			(a.slot_number ?? Infinity) - (b.slot_number ?? Infinity) ||
			(a.enclosure_component ?? '').localeCompare(b.enclosure_component ?? '', undefined, { numeric: true })
		);
	}

	// Group disks by controller for Topology tab
	interface ControllerGroup {
		pci: string;
		name: string;
		pcieLink?: import('$lib/types').PcieLink;
		disks: DiskHealth[];
	}

	function groupByController(diskList: DiskHealth[]): ControllerGroup[] {
		const groups = new Map<string, ControllerGroup>();
		for (const disk of diskList) {
			const pci = disk.controller_pci ?? 'unknown';
			const name = disk.controller_name ?? 'Unknown Controller';
			if (!groups.has(pci)) {
				// PCIe link state is per-controller; every disk on the
				// same controller carries the same value, so the first
				// non-null wins.
				groups.set(pci, { pci, name, pcieLink: disk.pcie_link, disks: [] });
			}
			groups.get(pci)!.disks.push(disk);
		}
		for (const group of groups.values()) group.disks.sort(byBay);
		// Sort groups: known controllers first, then by PCI address
		return [...groups.values()].sort((a, b) => a.pci.localeCompare(b.pci));
	}

	// PCIe per-lane bandwidth lookup. Values are the spec's effective
	// data rates (after 128b/130b for gen3+ and 8b/10b for gen1/2),
	// rounded to whole MB/s. Matches what `lspci -vv` reports as
	// "LnkSta:" bandwidth and what operators see on every PCIe-spec
	// reference page.
	function pcieLaneMbps(speedStr: string): number | null {
		// Kernel emits forms like "8.0 GT/s PCIe" or "8 GT/s" — take
		// the leading number, ignore the unit + suffix.
		const m = speedStr.match(/^([\d.]+)/);
		if (!m) return null;
		const gtps = parseFloat(m[1]);
		// Gen 1: 2.5 GT/s, 2: 5.0, 3: 8.0, 4: 16.0, 5: 32.0, 6: 64.0
		// Effective MB/s per lane (rounded): 250, 500, 985, 1969, 3938, 7877
		const table: Record<number, number> = {
			2.5: 250, 5: 500, 8: 985, 16: 1969, 32: 3938, 64: 7877,
		};
		return table[gtps] ?? null;
	}

	function formatPcieLink(link: import('$lib/types').PcieLink): string {
		// Show generation if we can derive it ("PCIe 3.0 x2"), else
		// fall back to the raw kernel string. PCIe 3.0 = 8 GT/s, etc.
		const m = link.current_speed.match(/^([\d.]+)/);
		const gtps = m ? parseFloat(m[1]) : null;
		const genTable: Record<number, string> = {
			2.5: '1.0', 5: '2.0', 8: '3.0', 16: '4.0', 32: '5.0', 64: '6.0',
		};
		const gen = gtps != null ? genTable[gtps] : null;
		const speed = gen ? `PCIe ${gen}` : link.current_speed;
		return `${speed} x${link.current_width}`;
	}

	function pcieTotalMbps(link: import('$lib/types').PcieLink): number | null {
		const perLane = pcieLaneMbps(link.current_speed);
		return perLane != null ? perLane * link.current_width : null;
	}

	function pcieLinkDowngraded(link: import('$lib/types').PcieLink): boolean {
		return link.current_speed !== link.max_speed || link.current_width !== link.max_width;
	}
</script>


{#if loading}
	<p class="text-muted-foreground">Loading...</p>
{:else}
	<!-- Tab bar -->
	<div class="mb-6 flex items-center border-b border-border">
		{#each [['devices', 'Devices'], ['smart', 'SMART Health'], ['topology', 'Topology']] as [tab, label]}
			<button
				onclick={() => { activeTab = tab as DisksTab; }}
				class="px-4 py-2 text-sm font-medium transition-colors border-b-2 -mb-px
					{activeTab === tab
						? 'border-primary text-foreground'
						: 'border-transparent text-muted-foreground hover:text-foreground'}"
			>
				{label}
			</button>
		{/each}
		<div class="ml-auto pb-1">
			<Button size="sm" variant="secondary" onclick={refresh}>Refresh</Button>
		</div>
	</div>

	<!-- Devices tab -->
	{#if activeTab === 'devices'}
		<div class="overflow-x-auto">
		<table class="min-w-[1050px] w-full text-sm">
			<thead>
				<tr>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Device</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Size</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Media</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Interface</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Scheduler</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Spin-down</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Filesystem</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Status</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground w-px whitespace-nowrap">Actions</th>
				</tr>
			</thead>
			<tbody>
				{#each blockDevices as dev}
					{const children = $derived(blockDevices.filter(child => child.parent_path === dev.path && child.dev_type === 'part'))}
					{const needsPreparation = $derived(dev.dev_type === 'disk' && (!!dev.partition_table_type || children.length > 0 || !!dev.fs_type))}
					<tr
						class="border-b border-border {dev.dev_type === 'part' ? 'bg-muted/10' : ''} {schedulerPending[dev.path] ? 'pointer-events-none opacity-50' : ''}"
						aria-busy={schedulerPending[dev.path] || undefined}
					>
						<td class="p-3 font-mono text-sm {dev.dev_type === 'part' ? 'pl-8' : ''}">{dev.path}</td>
						<td class="p-3">{formatBytes(dev.size_bytes)}</td>
						<td class="p-3">
							{#if dev.dev_type === 'disk'}
								<div class="flex items-center gap-2">
									<span class="rounded px-1.5 py-0.5 text-xs font-semibold {deviceClassBadge(dev.media ?? '')}" title={`Media source: ${dev.media_source}`}>
										{dev.media?.toUpperCase() ?? 'Unknown'}
									</span>
									<select
										class="rounded border border-border bg-background px-1 py-0.5 text-xs text-foreground"
										value={dev.type_source === 'manual' ? dev.media ?? 'auto' : 'auto'}
										title="Override detected media (for VMs where it's wrong); interface is unchanged"
										onchange={(e) => setDiskType(dev, e.currentTarget.value)}
										disabled={schedulerPending[dev.path]}
									>
										<option value="auto">Auto</option>
										<option value="ssd">SSD</option>
										<option value="hdd">HDD</option>
									</select>
									{#if dev.type_source === 'manual'}
										<span class="text-xs text-amber-400" title={idKindNote(dev.id_kind)}>
											manual{dev.id_kind === 'volatile' ? ' ⚠' : ''}
										</span>
									{/if}
								</div>
							{/if}
						</td>
						<td class="p-3 text-xs">
							{#if dev.dev_type === 'disk'}
								<span class="font-semibold uppercase" title={`Interface source: ${dev.interface_source}`}>{dev.native_interface ?? 'Unknown'}</span>
								{#if dev.transport && dev.transport.toLowerCase() !== dev.native_interface}
									<span class="ml-1 text-muted-foreground">via {dev.transport.toUpperCase()}</span>
								{/if}
							{/if}
						</td>
						<td class="min-w-48 p-3">
							{#if dev.dev_type === 'disk' && dev.io_scheduler}
								<select
									class="w-full rounded border border-border bg-background px-2 py-1 text-xs text-foreground"
									value={schedulerValues[dev.path] ?? dev.io_scheduler.configured ?? ''}
									onchange={(e) => setIoScheduler(dev, e.currentTarget.value)}
									disabled={schedulerPending[dev.path] || !hasRootAccess}
									aria-label={`I/O scheduler for ${dev.path}`}
									title={hasRootAccess ? 'Persist an I/O scheduler for this disk' : 'Administrator access is required to change the I/O scheduler'}
								>
									<option value="">Unmanaged (leave active unchanged)</option>
									{#if dev.io_scheduler.configured && !dev.io_scheduler.available.includes(dev.io_scheduler.configured)}
										<option value={dev.io_scheduler.configured} disabled>{dev.io_scheduler.configured} (unavailable)</option>
									{/if}
									{#each dev.io_scheduler.available as scheduler (scheduler)}
										<option value={scheduler}>{scheduler}</option>
									{/each}
								</select>
								<div class="mt-1 text-xs text-muted-foreground">Active: {dev.io_scheduler.active}</div>
							{:else}
								<span class="text-muted-foreground">—</span>
							{/if}
						</td>
						<td class="p-3">
							{#if dev.spindown && (dev.spindown.supported || dev.spindown.timeout_minutes !== null)}
								<select
									class="rounded border border-border bg-background px-2 py-1 text-xs text-foreground"
									value={spindownPending[dev.path] ?? String(dev.spindown.timeout_minutes ?? '')}
									onchange={(e) => setSpindown(dev, e.currentTarget.value)}
									disabled={spindownPending[dev.path] !== undefined || !hasRootAccess}
									aria-label={`Spin-down timeout for ${dev.path}`}
									title={hasRootAccess ? 'Idle time before this disk spins down' : 'Administrator access is required to change the spin-down timeout'}
								>
									<option value="">Off</option>
									{#each SPINDOWN_OPTIONS as option (option.minutes)}
										<option value={String(option.minutes)} disabled={!dev.spindown.supported}>{option.label}</option>
									{/each}
								</select>
							{:else if dev.spindown}
								<span class="text-xs text-muted-foreground" title="Only SATA hard disks have the standby timer NASty uses">Not supported</span>
							{:else}
								<span class="text-muted-foreground">—</span>
							{/if}
						</td>
						<td class="p-3 font-mono text-xs text-muted-foreground">{dev.fs_type ?? '—'}</td>
						<td class="p-3">
							{#if dev.dev_type === 'disk' && smartFor(dev)?.standby}
								<Badge variant="outline" class="mr-1 border-sky-800 bg-sky-950 text-sky-300" title="Spun down at the last SMART poll">Standby</Badge>
							{/if}
							{#if dev.in_use}
								<Badge variant="default">In use</Badge>
							{:else}
								<Badge variant="secondary">{needsPreparation ? 'Needs preparation' : 'Free'}</Badge>
								{#if dev.fs_type && !needsPreparation}
									<Badge variant="outline" class="ml-1 border-amber-700 text-amber-400">Has signatures</Badge>
								{/if}
							{/if}
						</td>
						<td class="p-3 w-px whitespace-nowrap">
							{#if !dev.in_use && (needsPreparation || (dev.dev_type === 'part' && dev.fs_type))}
								<Button variant="destructive" size="xs" onclick={() => wipe(dev)} disabled={schedulerPending[dev.path] || wipePending[dev.path] || !hasRootAccess}>
									{wipePending[dev.path] ? 'Working...' : dev.dev_type === 'disk' ? 'Wipe disk' : 'Clear filesystem signatures'}
								</Button>
							{/if}
						</td>
					</tr>
				{/each}
			</tbody>
		</table>
		</div>
		{#if blockDevices.some((dev) => dev.spindown?.supported)}
			<p class="mt-3 text-xs text-muted-foreground">Changing a spin-down timeout wakes the disk if it is asleep. While a disk with a timeout sits idle, SMART polls only check whether it is asleep, so it can spin down with SMART on; it is read in full again once it is used, or after a day. If a disk still never reaches standby, raise the SMART poll interval under Settings → SMART Poll Interval.</p>
		{/if}

	<!-- SMART Health tab -->
	{:else if activeTab === 'smart'}
		{#if isVirtual}
			<p class="mb-4 text-sm text-muted-foreground">Virtual disks usually do not expose SMART data. Monitoring can still work for disks or controllers passed through from the host.</p>
		{/if}
		<div class="mb-4 flex items-center gap-4">
			{#if smartProtocol}
				<Badge variant={smartProtocol.enabled ? 'default' : 'secondary'}>
					{smartProtocol.enabled ? 'Enabled' : 'Disabled'}
				</Badge>
				<Button variant="secondary" size="xs" onclick={toggleSmart} disabled={!hasRootAccess} title={hasRootAccess ? `${smartProtocol.enabled ? 'Disable' : 'Enable'} SMART monitoring` : 'Administrator access is required to manage SMART monitoring'}>
					{smartProtocol.enabled ? 'Disable' : 'Enable'}
				</Button>
			{/if}
		</div>

		{#if !smartProtocol?.enabled}
			<p class="text-sm text-muted-foreground">Enable SMART monitoring above to see disk health data.</p>
		{:else if disks.length === 0}
			<p class="text-sm text-muted-foreground">No disks detected or smartctl not available.</p>
		{:else}
			{#each disks as disk (diskKey(disk))}
				{const unavailable = $derived(disk.smart_status === 'UNAVAILABLE')}
				{const key = $derived(diskKey(disk))}
				<Card class="mb-4 {!disk.health_passed && !unavailable ? 'border-red-900' : ''}">
					<CardContent class="pt-5">
						<div class="mb-4 flex items-center gap-4">
							<span class="rounded px-2.5 py-1 text-xs font-bold
								{unavailable
									? 'bg-muted text-muted-foreground'
									: disk.health_passed
										? 'bg-green-950 text-green-400'
										: 'bg-red-950 text-red-400'}">
								{disk.smart_status}
							</span>
							<div class="flex flex-1 items-baseline gap-3">
								<strong class="font-mono">{disk.device}</strong>
								{#if disk.transport}
									<span class="rounded bg-muted px-1.5 py-0.5 text-xs font-mono text-muted-foreground" title="smartctl transport flag — physical drive behind a RAID controller">{disk.transport}</span>
								{/if}
								{#if disk.ata_port}
									<span class="rounded bg-muted px-1.5 py-0.5 text-xs font-mono text-muted-foreground">{disk.ata_port}</span>
								{/if}
								{#if bayLabel(disk)}
									<span class="rounded bg-muted px-1.5 py-0.5 text-xs font-mono text-muted-foreground" title="SES enclosure bay ({disk.enclosure_component})">{bayLabel(disk)}</span>
								{/if}
								<span class="text-sm text-muted-foreground">{disk.model}</span>
							</div>
							{#if hasRootAccess && disk.enclosure_id && disk.enclosure_component}
								{#if locating[key]}
									<Button variant="secondary" size="xs" onclick={() => locate(disk, false)} title="Turn the bay's locate LED off">
										Stop identify ({locating[key]}s)
									</Button>
								{:else}
									<Button variant="secondary" size="xs" onclick={() => locate(disk, true)} title="Blink the bay's locate LED for {LOCATE_SECONDS} seconds">
										Identify
									</Button>
								{/if}
							{/if}
							<Button variant="secondary" size="xs" onclick={() => expandedDisk = expandedDisk === key ? null : key}>
								{expandedDisk === key ? 'Hide' : 'Details'}
							</Button>
						</div>

						<div class="flex flex-wrap gap-6">
							<div class="flex flex-col">
								<span class="text-[0.7rem] uppercase text-muted-foreground">Capacity</span>
								<span class="text-sm font-semibold">{formatBytes(disk.capacity_bytes)}</span>
							</div>
							<div class="flex flex-col">
								<span class="text-[0.7rem] uppercase text-muted-foreground">Serial</span>
								<span class="font-mono text-sm font-semibold">{disk.serial}</span>
							</div>
							<div class="flex flex-col">
								<span class="text-[0.7rem] uppercase text-muted-foreground">Firmware</span>
								<span class="font-mono text-sm font-semibold">{disk.firmware}</span>
							</div>
							{#if disk.temperature_c != null}
								<div class="flex flex-col">
									<span class="text-[0.7rem] uppercase text-muted-foreground">Temperature</span>
									<span class="text-sm font-semibold {disk.temperature_c > 55 ? 'text-red-400' : disk.temperature_c > 45 ? 'text-amber-500' : ''}">
										{formatTemp(disk.temperature_c)}
									</span>
								</div>
							{/if}
							{#if disk.power_on_hours != null}
								<div class="flex flex-col">
									<span class="text-[0.7rem] uppercase text-muted-foreground">Power On</span>
									<span class="text-sm font-semibold">{formatHours(disk.power_on_hours)}</span>
								</div>
							{/if}
						</div>

						{#if expandedDisk === key && disk.attributes.length > 0}
							{const reallocated = $derived(findAttr(disk, ATA_TILE_IDS.reallocated))}
							{const pending = $derived(findAttr(disk, ATA_TILE_IDS.pendingSector))}
							{const offlineUnc = $derived(findAttr(disk, ATA_TILE_IDS.offlineUncorrectable))}
							{const crc = $derived(findAttr(disk, ATA_TILE_IDS.crcErrors))}
							{const spinRetry = $derived(findAttr(disk, ATA_TILE_IDS.spinRetry))}
							{const helium = $derived(findAttr(disk, ATA_TILE_IDS.helium))}
							{const speedDowngraded = $derived(disk.ata?.interface_speed_current
								&& disk.ata?.interface_speed_max
								&& disk.ata.interface_speed_current !== disk.ata.interface_speed_max)}
							<div class="mt-5 border-t border-border pt-4">
								<h4 class="mb-3 text-xs uppercase tracking-wide text-muted-foreground">ATA / SATA Health</h4>
								<div class="grid grid-cols-2 gap-x-6 gap-y-4 md:grid-cols-3 lg:grid-cols-4">
									{#if disk.ata?.interface_speed_current}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Interface Speed</span>
											<span class="text-sm font-semibold {speedDowngraded ? 'text-amber-500' : ''}" title={speedDowngraded ? 'Link trained below max — often a cable, backplane, or controller-port issue' : ''}>
												{disk.ata.interface_speed_current}{#if disk.ata.interface_speed_max && speedDowngraded}<span class="text-xs text-muted-foreground"> / max {disk.ata.interface_speed_max}</span>{/if}
											</span>
										</div>
									{/if}
									{#if disk.ata?.endurance_used_percent != null}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Endurance Used</span>
											<span class="text-sm font-semibold {disk.ata.endurance_used_percent >= 100 ? 'text-red-400' : disk.ata.endurance_used_percent >= 80 ? 'text-amber-500' : ''}" title="0 = new, 100 = nominal end of life. Computed by smartctl from the drive's wear-leveling attribute.">
												{disk.ata.endurance_used_percent}%
											</span>
										</div>
									{/if}
									{#if reallocated}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Reallocated Sectors</span>
											<span class="text-sm font-semibold {reallocated.raw_value > 0 ? 'text-red-400' : ''}">{reallocated.raw_value.toLocaleString()}</span>
										</div>
									{/if}
									{#if pending}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Pending Sectors</span>
											<span class="text-sm font-semibold {pending.raw_value > 0 ? 'text-amber-500' : ''}">{pending.raw_value.toLocaleString()}</span>
										</div>
									{/if}
									{#if offlineUnc}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Offline Uncorrectable</span>
											<span class="text-sm font-semibold {offlineUnc.raw_value > 0 ? 'text-red-400' : ''}">{offlineUnc.raw_value.toLocaleString()}</span>
										</div>
									{/if}
									{#if crc}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">CRC Errors</span>
											<span class="text-sm font-semibold {crc.raw_value > 0 ? 'text-amber-500' : ''}" title="Transport-level errors on the SATA link — often cable / port issue">{crc.raw_value.toLocaleString()}</span>
										</div>
									{/if}
									{#if spinRetry && spinRetry.raw_value > 0}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Spin Retry Count</span>
											<span class="text-sm font-semibold text-amber-500">{spinRetry.raw_value.toLocaleString()}</span>
										</div>
									{/if}
									{#if helium}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Helium Level</span>
											<span class="text-sm font-semibold {helium.value < helium.threshold ? 'text-red-400' : helium.value < helium.threshold * 1.5 ? 'text-amber-500' : ''}" title="Internal helium pressure as a normalized percentage. Drive fails when this drops below its threshold.">
												{helium.value}% <span class="text-xs text-muted-foreground">(threshold {helium.threshold}%)</span>
											</span>
										</div>
									{/if}
								</div>
							</div>

							<div class="mt-5 border-t border-border pt-4">
								<h4 class="mb-3 text-xs uppercase tracking-wide text-muted-foreground">SMART Attributes</h4>
								<table class="w-full text-xs">
									<thead>
										<tr>
											<th class="p-2 text-left text-[0.7rem] uppercase text-muted-foreground">ID</th>
											<th class="p-2 text-left text-[0.7rem] uppercase text-muted-foreground">Attribute</th>
											<th class="p-2 text-left text-[0.7rem] uppercase text-muted-foreground">Value</th>
											<th class="p-2 text-left text-[0.7rem] uppercase text-muted-foreground">Worst</th>
											<th class="p-2 text-left text-[0.7rem] uppercase text-muted-foreground">Thresh</th>
											<th class="p-2 text-left text-[0.7rem] uppercase text-muted-foreground">Raw</th>
											<th class="p-2 text-left text-[0.7rem] uppercase text-muted-foreground">Status</th>
										</tr>
									</thead>
									<tbody>
										{#each disk.attributes as attr}
											{const meta = $derived(ataAttributeMetadata(attr.id, attr.name))}
											{const tooltip = $derived(meta.description + (meta.ideal === 'low' ? '\n\nHigher raw values indicate degradation.' : meta.ideal === 'high' ? '\n\nLower raw values indicate degradation.' : ''))}
											<tr class="{meta.critical ? 'bg-amber-500/5' : ''} {attr.failing ? 'bg-red-400/10' : ''}">
												<td class="p-2 font-mono">{attr.id}</td>
												<td class="p-2" title={tooltip}>{meta.name}</td>
												<td class="p-2">{attr.value}</td>
												<td class="p-2">{attr.worst}</td>
												<td class="p-2">{attr.threshold}</td>
												<td class="p-2 font-mono">
													{attr.raw_value}{#if meta.ideal === 'low'}<span class="ml-1 text-[0.65rem] text-muted-foreground" title="Higher values indicate degradation">↑✗</span>{:else if meta.ideal === 'high'}<span class="ml-1 text-[0.65rem] text-muted-foreground" title="Lower values indicate degradation">↓✗</span>{/if}
												</td>
												<td class="p-2">
													{#if attr.failing}
														<span class="rounded bg-red-950 px-1.5 py-0.5 text-[0.7rem] font-bold text-red-400">FAIL</span>
													{:else if attr.value <= attr.threshold && attr.threshold > 0}
														<span class="text-[0.7rem] font-semibold text-amber-500">WARN</span>
													{:else}
														<span class="text-[0.7rem] font-semibold text-green-400">OK</span>
													{/if}
												</td>
											</tr>
										{/each}
									</tbody>
								</table>
							</div>
						{:else if expandedDisk === key && disk.nvme}
							{const n = $derived(disk.nvme)}
							{const spareLow = $derived(n.available_spare_percent <= n.available_spare_threshold_percent)}
							<div class="mt-5 border-t border-border pt-4">
								<h4 class="mb-3 text-xs uppercase tracking-wide text-muted-foreground">NVMe Health</h4>
								<div class="grid grid-cols-2 gap-x-6 gap-y-4 md:grid-cols-3 lg:grid-cols-4">
									<div class="flex flex-col">
										<span class="text-[0.7rem] uppercase text-muted-foreground">Endurance Used</span>
										<span class="text-sm font-semibold {n.percentage_used >= 100 ? 'text-red-400' : n.percentage_used >= 80 ? 'text-amber-500' : ''}">
											{n.percentage_used}%
										</span>
									</div>
									<div class="flex flex-col">
										<span class="text-[0.7rem] uppercase text-muted-foreground">Available Spare</span>
										<span class="text-sm font-semibold {spareLow ? 'text-red-400' : ''}">
											{n.available_spare_percent}% <span class="text-xs text-muted-foreground">(threshold {n.available_spare_threshold_percent}%)</span>
										</span>
									</div>
									<div class="flex flex-col">
										<span class="text-[0.7rem] uppercase text-muted-foreground">Critical Warning</span>
										<span class="text-sm font-semibold {n.critical_warning !== 0 ? 'text-red-400' : 'text-green-400'}">
											{n.critical_warning === 0 ? 'None' : `0x${n.critical_warning.toString(16).padStart(2, '0')}`}
										</span>
									</div>
									<div class="flex flex-col">
										<span class="text-[0.7rem] uppercase text-muted-foreground">Media Errors</span>
										<span class="text-sm font-semibold {n.media_errors > 0 ? 'text-red-400' : ''}">{n.media_errors}</span>
									</div>
									<div class="flex flex-col">
										<span class="text-[0.7rem] uppercase text-muted-foreground">Data Written</span>
										<span class="text-sm font-semibold">{formatNvmeDataUnits(n.data_units_written)}</span>
									</div>
									<div class="flex flex-col">
										<span class="text-[0.7rem] uppercase text-muted-foreground">Data Read</span>
										<span class="text-sm font-semibold">{formatNvmeDataUnits(n.data_units_read)}</span>
									</div>
									<div class="flex flex-col">
										<span class="text-[0.7rem] uppercase text-muted-foreground">Power Cycles</span>
										<span class="text-sm font-semibold">{n.power_cycles.toLocaleString()}</span>
									</div>
									<div class="flex flex-col">
										<span class="text-[0.7rem] uppercase text-muted-foreground">Unsafe Shutdowns</span>
										<span class="text-sm font-semibold">{n.unsafe_shutdowns.toLocaleString()}</span>
									</div>
									<div class="flex flex-col">
										<span class="text-[0.7rem] uppercase text-muted-foreground">Controller Busy</span>
										<span class="text-sm font-semibold">{formatMinutes(n.controller_busy_minutes)}</span>
									</div>
									<div class="flex flex-col">
										<span class="text-[0.7rem] uppercase text-muted-foreground">Error Log Entries</span>
										<span class="text-sm font-semibold {n.num_err_log_entries > 0 ? 'text-amber-500' : ''}">{n.num_err_log_entries.toLocaleString()}</span>
										{#if n.most_recent_error}
											<span class="text-xs text-muted-foreground" title="Status of the most recent entry in the NVMe error information log">{n.most_recent_error}</span>
										{/if}
									</div>
									{#if n.warning_temp_minutes > 0}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Above Warning Temp</span>
											<span class="text-sm font-semibold text-amber-500">{formatMinutes(n.warning_temp_minutes)}</span>
										</div>
									{/if}
									{#if n.critical_comp_minutes > 0}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Above Critical Temp</span>
											<span class="text-sm font-semibold text-red-400">{formatMinutes(n.critical_comp_minutes)}</span>
										</div>
									{/if}
									{#if n.temperature_sensors_c.length > 1}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Sensors</span>
											<span class="text-sm font-semibold">
												{n.temperature_sensors_c.map((t, i) => t == null ? `S${i + 1}: —` : `S${i + 1}: ${formatTemp(t)}`).join('  ')}
											</span>
										</div>
									{/if}
								</div>
							</div>
						{:else if expandedDisk === key && disk.scsi}
							{const s = $derived(disk.scsi)}
							{const anyUncorrected = $derived(s.read_errors.uncorrected_total + s.write_errors.uncorrected_total + s.verify_errors.uncorrected_total > 0)}
							<div class="mt-5 border-t border-border pt-4">
								<h4 class="mb-3 text-xs uppercase tracking-wide text-muted-foreground">SAS / SCSI Health</h4>
								<div class="grid grid-cols-2 gap-x-6 gap-y-4 md:grid-cols-3 lg:grid-cols-4">
									{#if s.transport_protocol}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Transport</span>
											<span class="text-sm font-semibold">{s.transport_protocol}</span>
										</div>
									{/if}
									{#if s.scsi_version}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">SCSI Version</span>
											<span class="text-sm font-semibold">{s.scsi_version}</span>
										</div>
									{/if}
									{#if s.rotation_rate != null}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Rotation</span>
											<span class="text-sm font-semibold">{s.rotation_rate === 0 ? 'SSD' : `${s.rotation_rate.toLocaleString()} RPM`}</span>
										</div>
									{/if}
									{#if s.form_factor}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Form Factor</span>
											<span class="text-sm font-semibold">{s.form_factor}</span>
										</div>
									{/if}
									{#if s.drive_trip_temp_c != null}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Drive Trip Temp</span>
											<span class="text-sm font-semibold">{formatTemp(s.drive_trip_temp_c)}</span>
										</div>
									{/if}
									{#if s.year_of_manufacture}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Manufactured</span>
											<span class="text-sm font-semibold">{s.year_of_manufacture}{s.week_of_manufacture ? ` w${s.week_of_manufacture}` : ''}</span>
										</div>
									{/if}
									{#if s.grown_defect_list != null}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Grown Defects</span>
											<span class="text-sm font-semibold {s.grown_defect_list > 10 ? 'text-red-400' : s.grown_defect_list > 0 ? 'text-amber-500' : ''}" title="Sectors moved to spare blocks since manufacture. Non-zero is normal on aging drives; sudden growth indicates wear.">{s.grown_defect_list.toLocaleString()}</span>
										</div>
									{/if}
									{#if s.power_on_minutes_since_format != null}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Hours Since Format</span>
											<span class="text-sm font-semibold">{Math.floor(s.power_on_minutes_since_format / 60).toLocaleString()}h</span>
										</div>
									{/if}
									{#if s.start_stop_cycles != null}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Start/Stop Cycles</span>
											<span class="text-sm font-semibold">
												{s.start_stop_cycles.toLocaleString()}{#if s.start_stop_cycles_designed}<span class="text-xs text-muted-foreground"> / {s.start_stop_cycles_designed.toLocaleString()}</span>{/if}
											</span>
										</div>
									{/if}
									{#if s.load_unload_cycles != null}
										<div class="flex flex-col">
											<span class="text-[0.7rem] uppercase text-muted-foreground">Load/Unload Cycles</span>
											<span class="text-sm font-semibold">
												{s.load_unload_cycles.toLocaleString()}{#if s.load_unload_cycles_designed}<span class="text-xs text-muted-foreground"> / {s.load_unload_cycles_designed.toLocaleString()}</span>{/if}
											</span>
										</div>
									{/if}
								</div>

								<h5 class="mt-5 mb-2 text-[0.7rem] uppercase tracking-wide text-muted-foreground">I/O Error Counters {#if anyUncorrected}<span class="ml-2 rounded bg-red-950 px-1.5 py-0.5 text-[0.65rem] font-bold text-red-400">UNCORRECTED ERRORS</span>{/if}</h5>
								<table class="w-full text-xs">
									<thead>
										<tr>
											<th class="p-2 text-left text-[0.65rem] uppercase text-muted-foreground"></th>
											<th class="p-2 text-right text-[0.65rem] uppercase text-muted-foreground">Uncorrected</th>
											<th class="p-2 text-right text-[0.65rem] uppercase text-muted-foreground">Corrected</th>
											<th class="p-2 text-right text-[0.65rem] uppercase text-muted-foreground">GB Processed</th>
										</tr>
									</thead>
									<tbody>
										{#each [{ label: 'Read', e: s.read_errors }, { label: 'Write', e: s.write_errors }, { label: 'Verify', e: s.verify_errors }] as row}
											<tr class="border-t border-border/30">
												<td class="p-2 font-semibold">{row.label}</td>
												<td class="p-2 text-right font-mono {row.e.uncorrected_total > 0 ? 'font-bold text-red-400' : ''}">{row.e.uncorrected_total.toLocaleString()}</td>
												<td class="p-2 text-right font-mono text-muted-foreground">{row.e.corrected_total.toLocaleString()}</td>
												<td class="p-2 text-right font-mono text-muted-foreground">{row.e.gigabytes_processed.toLocaleString(undefined, { maximumFractionDigits: 1 })}</td>
											</tr>
										{/each}
									</tbody>
								</table>

								{#if s.last_self_test}
									{const t = $derived(s.last_self_test)}
									<h5 class="mt-5 mb-2 text-[0.7rem] uppercase tracking-wide text-muted-foreground">Self-Test History ({s.self_test_count} recorded)</h5>
									<div class="flex flex-wrap items-baseline gap-x-3 gap-y-1 text-sm">
										<span class="font-semibold">{t.code}</span>
										<span class="rounded px-1.5 py-0.5 text-[0.7rem] font-bold {t.in_progress ? 'bg-blue-950 text-blue-400' : t.passed ? 'bg-green-950 text-green-400' : 'bg-amber-950 text-amber-400'}">
											{t.in_progress ? 'IN PROGRESS' : t.passed ? 'PASSED' : 'ABORTED'}
										</span>
										<span class="text-xs text-muted-foreground">{t.result}</span>
										{#if t.power_on_hours != null && disk.power_on_hours != null}
											<span class="text-xs text-muted-foreground">
												— {(disk.power_on_hours - t.power_on_hours).toLocaleString()} hours ago
											</span>
										{/if}
									</div>
								{/if}
							</div>
						{:else if expandedDisk === key}
							<p class="mt-4 text-sm text-muted-foreground">No detailed SMART data available for this drive.</p>
						{/if}
					</CardContent>
				</Card>
			{/each}
		{/if}

	<!-- Topology tab -->
	{:else if activeTab === 'topology'}
		{#if smartProtocol?.enabled && disks.length > 0}
			{#each groupByController(disks) as group}
				{const link = $derived(group.pcieLink)}
				{const linkMbps = $derived(link ? pcieTotalMbps(link) : null)}
				{const linkDowngraded = $derived(link ? pcieLinkDowngraded(link) : false)}
				{const chipsetIntegrated = $derived(!link && group.pci !== 'unknown')}
				{const hasBays = $derived(group.disks.some((d) => d.enclosure_id))}
				<div class="mb-6">
					<div class="mb-3 flex items-baseline gap-3">
						<h3 class="text-sm font-semibold text-foreground">{group.name}</h3>
						<span class="rounded bg-muted px-2 py-0.5 font-mono text-xs text-muted-foreground">PCI {group.pci}</span>
						{#if link}
							<span
								class="rounded px-2 py-0.5 font-mono text-xs {linkDowngraded ? 'bg-amber-950 text-amber-400' : 'bg-muted text-muted-foreground'}"
								title={linkDowngraded
									? `Link trained down — max ${link.max_speed} x${link.max_width}. Common causes: PCIe ASPM power saving, broken backplane bifurcation, riser cable issue, or slot wired narrower than physically advertised.`
									: 'Upstream PCIe link to the host CPU. Total bandwidth = per-lane MB/s × width.'}
							>
								{formatPcieLink(link)}{#if linkMbps != null} ({linkMbps.toLocaleString()} MB/s){/if}
							</span>
						{:else if chipsetIntegrated}
							<span
								class="rounded bg-muted px-2 py-0.5 font-mono text-xs text-muted-foreground italic"
								title={'The kernel exposes no individual PCIe link for this controller — it\'s a chipset-integrated function (Intel PCH / AMD FCH), wired into the chipset\'s internal fabric rather than a discrete PCIe link. Aggregate bandwidth is the chipset\'s upstream DMI link, shared with every other chipset function (USB, integrated NICs, audio). Look up the chipset spec for the actual number.'}
							>
								chipset-integrated
							</span>
						{/if}
					</div>
					<table class="w-full text-sm">
						<thead>
							<tr>
								<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">{hasBays ? 'Bay / Port' : 'Port'}</th>
								<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Device</th>
								<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Model</th>
								<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Serial</th>
								<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Capacity</th>
								<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Temp</th>
								<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Health</th>
							</tr>
						</thead>
						<tbody>
							{#each group.disks as disk (diskKey(disk))}
								<tr class="border-b border-border">
									<td class="p-3 font-mono text-sm font-semibold">{bayLabel(disk) ?? disk.ata_port ?? '—'}</td>
									<td class="p-3 font-mono text-sm">{diskLabel(disk)}</td>
									<td class="p-3 text-sm">{disk.model}</td>
									<td class="p-3 font-mono text-xs text-muted-foreground">{disk.serial}</td>
									<td class="p-3 text-sm">{formatBytes(disk.capacity_bytes)}</td>
									<td class="p-3 text-sm {disk.temperature_c != null && disk.temperature_c > 55 ? 'text-red-400' : disk.temperature_c != null && disk.temperature_c > 45 ? 'text-amber-500' : ''}">
										{formatTemp(disk.temperature_c) ?? '—'}
									</td>
									<td class="p-3">
										<span class="rounded px-2 py-0.5 text-xs font-bold
											{disk.smart_status === 'UNAVAILABLE'
												? 'bg-muted text-muted-foreground'
												: disk.health_passed
													? 'bg-green-950 text-green-400'
													: 'bg-red-950 text-red-400'}">
											{disk.smart_status}
										</span>
									</td>
								</tr>
							{/each}
						</tbody>
					</table>
				</div>
			{/each}
		{:else}
			<!-- Show basic topology from block devices (no SMART needed) -->
			{const wholeDiskDevices = $derived(blockDevices.filter(d => !d.path.match(/\d+$/) || d.dev_type === 'disk'))}
			{#if wholeDiskDevices.length === 0}
				<p class="text-sm text-muted-foreground">No disk devices detected.</p>
			{:else}
				<table class="w-full text-sm">
					<thead>
						<tr>
							<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Device</th>
							<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Media</th>
							<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Interface</th>
							<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Capacity</th>
							<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Filesystem</th>
							<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Mount</th>
						</tr>
					</thead>
					<tbody>
						{#each blockDevices as dev}
							<tr class="border-b border-border">
								<td class="p-3 font-mono text-sm">{dev.path}</td>
								<td class="p-3">{#if dev.dev_type === 'disk'}<Badge variant="secondary" class={deviceClassBadge(dev.media ?? '')}>{dev.media?.toUpperCase() ?? 'Unknown'}</Badge>{/if}</td>
								<td class="p-3 text-xs">{#if dev.dev_type === 'disk'}{dev.native_interface?.toUpperCase() ?? 'Unknown'}{#if dev.transport && dev.transport.toLowerCase() !== dev.native_interface}<span class="ml-1 text-muted-foreground">via {dev.transport.toUpperCase()}</span>{/if}{/if}</td>
								<td class="p-3 text-sm">{formatBytes(dev.size_bytes)}</td>
								<td class="p-3 font-mono text-xs text-muted-foreground">{dev.fs_type ?? '—'}</td>
								<td class="p-3 font-mono text-xs text-muted-foreground">{dev.mount_point ?? '—'}</td>
							</tr>
						{/each}
					</tbody>
				</table>
				{#if !smartProtocol?.enabled}
					<p class="mt-3 text-xs text-muted-foreground">Enable SMART monitoring for detailed topology with controller, model, serial, and health info.</p>
				{/if}
			{/if}
		{/if}
	{/if}
{/if}
