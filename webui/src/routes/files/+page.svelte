<script lang="ts">
	import { onMount } from 'svelte';
	import type { ExternalDrive, Job } from '$lib/types';
	import { goto } from '$app/navigation';
	import { Card, CardContent } from '$lib/components/ui/card';
	import { Button } from '$lib/components/ui/button';
	import { FolderOpen, File, ArrowUp, Upload, FolderPlus, Trash2, Image, Film, Music, FileText, Download, Pencil, Copy, FolderInput, Share2, Check, RotateCcw, Calculator, Loader2, HardDrive } from '@lucide/svelte';
	import SortTh from '$lib/components/SortTh.svelte';
	import PathPicker from '$lib/components/PathPicker.svelte';
	import { getClient } from '$lib/client';
	import { normalizeShareDownloadLimit } from '$lib/public-share';
	import { withToast, error as toastError, success as toastSuccess } from '$lib/toast.svelte';
	import { confirm } from '$lib/confirm.svelte';
	import { requiredFieldCls } from '$lib/utils';
	import MediaPreview from '$lib/components/MediaPreview.svelte';

	interface FileEntry {
		name: string;
		is_dir: boolean;
		size: number;
		modified: number;
	}

	let currentPath = $state('');
	let entries: FileEntry[] = $state([]);
	let loading = $state(true);
	let showHidden = $state(false);

	// Preview state
	let previewFile: FileEntry | null = $state(null);

	const IMAGE_EXT = new Set(['jpg', 'jpeg', 'png', 'gif', 'webp', 'svg', 'bmp', 'avif', 'ico']);
	const VIDEO_EXT = new Set(['mp4', 'm4v', 'webm', 'ogv', 'mkv', 'avi', 'mov']);
	const AUDIO_EXT = new Set(['mp3', 'ogg', 'oga', 'wav', 'flac', 'aac', 'm4a', 'wma', 'opus']);
	const TEXT_EXT = new Set(['txt', 'log', 'md', 'csv', 'conf', 'cfg', 'ini', 'yml', 'yaml', 'toml', 'json', 'xml', 'html', 'htm', 'css', 'js', 'ts', 'rs', 'py', 'sh', 'bash', 'nix', 'c', 'h', 'cpp', 'go', 'java', 'rb', 'php', 'sql', 'dockerfile']);
	const PDF_EXT = new Set(['pdf']);

	function fileExt(name: string): string {
		const dot = name.lastIndexOf('.');
		return dot >= 0 ? name.slice(dot + 1).toLowerCase() : '';
	}

	function fileCategory(name: string): 'image' | 'video' | 'audio' | 'pdf' | 'text' | 'other' {
		const ext = fileExt(name);
		if (IMAGE_EXT.has(ext)) return 'image';
		if (VIDEO_EXT.has(ext)) return 'video';
		if (AUDIO_EXT.has(ext)) return 'audio';
		if (PDF_EXT.has(ext)) return 'pdf';
		if (TEXT_EXT.has(ext)) return 'text';
		return 'other';
	}

	function isPreviewable(entry: FileEntry): boolean {
		return !entry.is_dir && fileCategory(entry.name) !== 'other';
	}

	function contentUrl(entry: FileEntry): string {
		const path = currentPath ? `${currentPath}/${entry.name}` : entry.name;
		// No ?token= — browsers send the session cookie automatically with
		// same-origin <img>/<video>/<audio>/<iframe> requests.
		return `/api/files/content?path=${encodeURIComponent(path)}`;
	}

	function openPreview(entry: FileEntry) {
		if (isPreviewable(entry)) {
			previewFile = entry;
		} else {
			// Non-previewable files — trigger download
			const a = document.createElement('a');
			a.href = contentUrl(entry);
			a.download = entry.name;
			a.click();
		}
	}

	let previewText = $state('');
	async function loadTextPreview(entry: FileEntry) {
		try {
			const path = currentPath ? `${currentPath}/${entry.name}` : entry.name;
			const res = await fetch(`/api/files/content?path=${encodeURIComponent(path)}`);
			previewText = await res.text();
		} catch {
			previewText = 'Failed to load file content';
		}
	}

	$effect(() => {
		if (previewFile && fileCategory(previewFile.name) === 'text') {
			loadTextPreview(previewFile);
		} else {
			previewText = '';
		}
		// Switching files (or closing the modal) must drop the edit
		// buffer so the next open starts in read mode.
		editing = false;
		editBuffer = '';
	});

	const visibleEntries = $derived.by(() => {
		const filtered = showHidden ? entries : entries.filter(e => !e.name.startsWith('.'));
		const sign = sortDir === 'asc' ? 1 : -1;
		const sorted = [...filtered].sort((a, b) => {
			// Directories first regardless of column. Most users navigate
			// by folder, and inverting that within a "size" or "modified"
			// sort would make the listing harder to scan.
			if (a.is_dir !== b.is_dir) return a.is_dir ? -1 : 1;
			let cmp = 0;
			if (sortKey === 'name') {
				cmp = a.name.localeCompare(b.name, undefined, { numeric: true, sensitivity: 'base' });
			} else if (sortKey === 'size') {
				cmp = a.size - b.size;
			} else {
				cmp = a.modified - b.modified;
			}
			// Fall back to name as a tiebreaker so equal-mtime/size rows
			// stay stably ordered between renders.
			if (cmp === 0) {
				cmp = a.name.localeCompare(b.name, undefined, { numeric: true, sensitivity: 'base' });
			}
			return sign * cmp;
		});
		return sorted;
	});

	// Upload state
	let uploading = $state(false);
	let uploadProgress = $state(0);
	let uploadName = $state('');

	class FileUploadError extends Error {
		status: number;
		overwriteAllowed: boolean;

		constructor(message: string, status: number, overwriteAllowed = false) {
			super(message);
			this.status = status;
			this.overwriteAllowed = overwriteAllowed;
		}
	}

	// Mkdir state
	let showMkdir = $state(false);
	let newDirName = $state('');
	let mkdirTried = $state(false);

	// Delete confirmation
	let deleteTarget: FileEntry | null = $state(null);

	// Guest share creation (#474). `shareTarget` opens the dialog; once the
	// link is minted `shareUrl` holds the one-time URL (the engine never
	// returns it again).
	let shareTarget: FileEntry | null = $state(null);
	let shareExpiry = $state('7'); // days; '0' = never
	let sharePassword = $state('');
	let shareMaxDownloads = $state<number | undefined>(undefined);
	let shareNote = $state('');
	let shareBusy = $state(false);
	let shareError = $state('');
	let shareUrl: string | null = $state(null);
	let shareCopied = $state(false);
	let canCreateGuestShares = $state(false);
	let isAdmin = $state(false);

	function openShare(entry: FileEntry) {
		shareTarget = entry;
		shareExpiry = '7';
		sharePassword = '';
		shareMaxDownloads = undefined;
		shareNote = '';
		shareError = '';
		shareUrl = null;
		shareCopied = false;
	}

	async function createShare() {
		if (!shareTarget) return;
		shareError = '';
		const rel = currentPath ? `${currentPath}/${shareTarget.name}` : shareTarget.name;
		// The engine takes absolute paths under /fs; the browser works in
		// /fs-relative paths, so re-add the prefix here.
		const abs = `/fs/${rel}`;
		const days = parseInt(shareExpiry, 10);
		const expires_at = days > 0 ? Math.floor(Date.now() / 1000) + days * 86400 : null;
		let maxDl: number | null;
		try {
			maxDl = normalizeShareDownloadLimit(shareMaxDownloads);
		} catch (error) {
			shareError = error instanceof Error ? error.message : 'Invalid download limit';
			toastError(shareError);
			return;
		}
		shareBusy = true;
		try {
			const res = await getClient().call<{ share: unknown; token: string }>('guestshare.create', {
				paths: [abs],
				expires_at,
				password: sharePassword ? sharePassword : null,
				max_downloads: maxDl,
				note: shareNote.trim() ? shareNote.trim() : null
			});
			shareUrl = `${location.origin}/share/${res.token}`;
			toastSuccess('Share link created');
		} catch (error) {
			shareError = error instanceof Error ? error.message : 'Could not create the share link';
			toastError(shareError);
		} finally {
			shareBusy = false;
		}
	}

	async function copyShareUrl() {
		if (!shareUrl) return;
		try {
			await navigator.clipboard.writeText(shareUrl);
			shareCopied = true;
			setTimeout(() => (shareCopied = false), 2000);
		} catch {
			toastError('Could not copy to clipboard');
		}
	}

	// Rename inline
	let renameTarget: FileEntry | null = $state(null);
	let renameValue = $state('');
	let renameTried = $state(false);

	// Multi-select for bulk actions. Keyed by entry.name within the
	// current directory — clears automatically on browse() since
	// `selected` is reset whenever currentPath changes.
	let selected: Set<string> = $state(new Set());
	// On-demand recursive folder sizes (the Calculate-size action), keyed by
	// entry.name within the current directory. Cleared on navigate.
	let folderSizes: Record<string, number | 'loading' | 'error'> = $state({});
	$effect(() => { void currentPath; selected = new Set(); folderSizes = {}; });

	// Copy / Move picker. `pickerMode` controls which API the chosen
	// destination is fed into; `pickerTargets` is the list of entries
	// the action will iterate (either a single-row click or the
	// current multi-select). Using a list keeps the single and bulk
	// flows on one code path.
	let pickerOpen = $state(false);
	let pickerMode: 'copy' | 'move' = $state('copy');
	let pickerTargets: FileEntry[] = $state([]);
	let bulkActionRunning = $state(false);
	let bulkActionStatus = $state('');
	let bulkDeleteConfirm = $state(false);

	function isSelected(name: string): boolean { return selected.has(name); }
	function toggleSelected(name: string) {
		const next = new Set(selected);
		if (next.has(name)) next.delete(name); else next.add(name);
		selected = next;
	}
	function clearSelection() { selected = new Set(); }
	function toggleSelectAll() {
		if (selected.size === visibleEntries.length && visibleEntries.length > 0) {
			selected = new Set();
		} else {
			selected = new Set(visibleEntries.map(e => e.name));
		}
	}
	function selectedEntries(): FileEntry[] {
		return visibleEntries.filter(e => selected.has(e.name));
	}

	function openPicker(targets: FileEntry[], mode: 'copy' | 'move') {
		if (targets.length === 0) return;
		pickerTargets = targets;
		pickerMode = mode;
		pickerOpen = true;
	}

	// PathPicker returns absolute paths like "/fs/tank/photos". The
	// files API takes paths relative to /fs, so we strip that prefix
	// before issuing the per-entry request.
	function relFromHostPath(abs: string): string {
		const stripped = abs.replace(/^\/fs\/?/, '');
		return stripped;
	}

	async function runPickerAction(destAbs: string) {
		pickerOpen = false;
		const destRel = relFromHostPath(destAbs);
		const targets = pickerTargets.slice();
		pickerTargets = [];
		// Copying or moving onto itself is skipped silently.
		const items = targets
			.map((entry) => ({
				name: entry.name,
				from: currentPath ? `${currentPath}/${entry.name}` : entry.name,
				to: destRel ? `${destRel}/${entry.name}` : entry.name,
			}))
			.filter((item) => item.from !== item.to);
		if (pickerMode === 'copy') {
			await startCopy(items);
		} else {
			await runMove(items);
		}
		clearSelection();
		await browse(currentPath);
	}

	// Copies run as engine jobs (#1080): one request starts the whole batch,
	// and its progress is polled from /api/files/jobs.
	async function startCopy(items: { from: string; to: string }[]) {
		if (items.length === 0) return;
		try {
			const res = await fetch('/api/files/copy', {
				method: 'POST',
				headers: { 'Content-Type': 'application/json' },
				body: JSON.stringify({ items: items.map(({ from, to }) => ({ from, to })) }),
			});
			const data = await res.json().catch(() => ({}));
			if (!res.ok) {
				toastError(`Copy failed: ${data.error || res.statusText}`);
				return;
			}
			watchedJobs = [...watchedJobs, (data as Job).id];
		} catch (e) {
			toastError(`Copy failed: ${e instanceof Error ? e.message : String(e)}`);
			return;
		}
		await loadCopyJobs();
	}

	async function runMove(items: { name: string; from: string; to: string }[]) {
		bulkActionRunning = true;
		const errors: string[] = [];
		for (let i = 0; i < items.length; i++) {
			const item = items[i];
			bulkActionStatus = `move ${i + 1}/${items.length}: ${item.name}`;
			try {
				const res = await fetch('/api/files/rename', {
					method: 'POST',
					headers: { 'Content-Type': 'application/json' },
					body: JSON.stringify({ from: item.from, to: item.to }),
				});
				if (!res.ok) {
					const data = await res.json().catch(() => ({}));
					errors.push(`${item.name}: ${data.error || res.statusText}`);
				}
			} catch (e) {
				errors.push(`${item.name}: ${e instanceof Error ? e.message : String(e)}`);
			}
		}
		bulkActionRunning = false;
		bulkActionStatus = '';
		if (errors.length > 0) {
			alert(`move finished with ${errors.length} error(s):\n\n${errors.join('\n')}`);
		}
	}

	const DISMISSED_JOBS_KEY = 'nasty.files.dismissedCopyJobs';
	let copyJobs: Job[] = $state([]);
	// Jobs started or seen running here; they stay listed when they succeed.
	let watchedJobs: string[] = $state([]);
	let dismissedJobs: string[] = $state(readDismissedJobs());
	let copyJobsTimer: ReturnType<typeof setTimeout> | undefined;

	// Running copies, failed ones until dismissed (so a closed tab does not
	// lose them), and successes this page watched.
	const visibleCopyJobs = $derived(
		copyJobs.filter((job) =>
			job.state === 'running' ||
			(!dismissedJobs.includes(job.id) && (job.state !== 'succeeded' || watchedJobs.includes(job.id)))
		)
	);

	function readDismissedJobs(): string[] {
		try {
			return JSON.parse(localStorage.getItem(DISMISSED_JOBS_KEY) ?? '[]');
		} catch {
			return [];
		}
	}

	function dismissCopyJob(id: string) {
		// Finished jobs leave the engine within a day; keep only ids still listed.
		dismissedJobs = [...dismissedJobs.filter((d) => copyJobs.some((j) => j.id === d)), id];
		try {
			localStorage.setItem(DISMISSED_JOBS_KEY, JSON.stringify(dismissedJobs));
		} catch {
			// Private windows can refuse storage; the dismissal still holds here.
		}
	}

	async function loadCopyJobs() {
		clearTimeout(copyJobsTimer);
		try {
			const res = await fetch('/api/files/jobs');
			if (res.ok) {
				const next: Job[] = await res.json();
				const wasRunning = copyJobs.filter((j) => j.state === 'running').map((j) => j.id);
				const finished = next.some((j) => j.state !== 'running' && wasRunning.includes(j.id));
				watchedJobs = [...new Set([...watchedJobs, ...next.filter((j) => j.state === 'running').map((j) => j.id)])];
				copyJobs = next;
				if (finished) await browse(currentPath);
			}
		} catch {
			// Keep the last list; the next poll retries.
		}
		if (copyJobs.some((j) => j.state === 'running')) {
			copyJobsTimer = setTimeout(loadCopyJobs, 1000);
		}
	}

	function copyJobTitle(job: Job): string {
		const dest = job.target.replace(/^\/fs\/?/, '') || '/';
		if (job.state === 'running') return `Copying to ${dest}`;
		if (job.state === 'succeeded') return `Copied to ${dest}`;
		return `Copy to ${dest} finished with errors`;
	}

	async function runBulkDelete() {
		bulkDeleteConfirm = false;
		const targets = selectedEntries();
		if (targets.length === 0) return;
		bulkActionRunning = true;
		const errors: string[] = [];
		for (let i = 0; i < targets.length; i++) {
			const entry = targets[i];
			bulkActionStatus = `delete ${i + 1}/${targets.length}: ${entry.name}`;
			const path = currentPath ? `${currentPath}/${entry.name}` : entry.name;
			try {
				const res = await fetch(`/api/files?path=${encodeURIComponent(path)}`, { method: 'DELETE' });
				if (!res.ok) {
					const data = await res.json().catch(() => ({}));
					errors.push(`${entry.name}: ${data.error || res.statusText}`);
				}
			} catch (e) {
				errors.push(`${entry.name}: ${e instanceof Error ? e.message : String(e)}`);
			}
		}
		bulkActionRunning = false;
		bulkActionStatus = '';
		if (errors.length > 0) {
			alert(`Delete finished with ${errors.length} error(s):\n\n${errors.join('\n')}`);
		}
		clearSelection();
		await browse(currentPath);
	}

	// Edit (text files in the preview modal)
	let editing = $state(false);
	let editBuffer = $state('');
	let editSaving = $state(false);

	// Sort state — directories always group above files; within each
	// group we order by the user's chosen column and direction.
	type SortKey = 'name' | 'size' | 'modified';
	let sortKey = $state<SortKey>('name');
	let sortDir = $state<'asc' | 'desc'>('asc');
	function toggleSort(key: SortKey) {
		if (sortKey === key) {
			sortDir = sortDir === 'asc' ? 'desc' : 'asc';
		} else {
			sortKey = key;
			sortDir = key === 'name' ? 'asc' : 'desc';
		}
	}

	// Optional `?path=` deep-link (used by the Subvolumes page's
	// "Restore files…" to drop the operator straight into a snapshot).
	onMount(() => {
		const initial = new URLSearchParams(window.location.search).get('path');
		browse(initial ? initial.replace(/^\/fs\/?/, '') : '');
		loadCopyJobs();
		getClient().call<{ role: string; scoped: boolean }>('auth.me')
			.then((session) => {
				canCreateGuestShares = !session.scoped && (session.role === 'admin' || session.role === 'operator');
				isAdmin = !session.scoped && session.role === 'admin';
				if (isAdmin) loadExternalDrives();
			})
			.catch(() => { canCreateGuestShares = false; });
		return () => clearTimeout(copyJobsTimer);
	});

	// External drives (#1080) mount read-only and browse as `@external/<name>`.
	const EXTERNAL_PREFIX = '@external';
	const inExternal = $derived(currentPath.split('/').filter(Boolean)[0] === EXTERNAL_PREFIX);
	let externalDrives: ExternalDrive[] = $state([]);
	let externalBusy = $state('');

	async function loadExternalDrives() {
		try {
			externalDrives = await getClient().call<ExternalDrive[]>('device.external.list');
		} catch {
			externalDrives = [];
		}
	}

	async function mountExternal(drive: ExternalDrive) {
		externalBusy = drive.name;
		const mounted = await withToast(
			() => getClient().call<ExternalDrive>('device.external.mount', { device: drive.device }),
			`${drive.label || drive.name} mounted read-only`
		);
		externalBusy = '';
		await loadExternalDrives();
		if (mounted) await browse(`${EXTERNAL_PREFIX}/${mounted.name}`);
	}

	async function ejectExternal(drive: ExternalDrive) {
		externalBusy = drive.name;
		await withToast(
			() => getClient().call('device.external.unmount', { device: drive.name }),
			`${drive.label || drive.name} ejected; it can be unplugged`
		);
		externalBusy = '';
		await loadExternalDrives();
		if (inExternal) await browse('');
	}

	// True when the current path is inside a read-only snapshot, i.e. the
	// component after the filesystem (`<fs>/<subvol>@<snap>/…`) contains '@'.
	// In this mode the action bar offers Restore (copy back to the live
	// subvolume) and hides Move/Delete, which can't work on a RO snapshot.
	const inSnapshot = $derived.by(() => {
		const parts = currentPath.split('/').filter(Boolean);
		return parts.length >= 2 && parts[1].includes('@');
	});

	let restoreConfirm = $state(false);
	async function runRestore() {
		restoreConfirm = false;
		const targets = selectedEntries();
		if (targets.length === 0) return;
		const items = targets.map((e) => (currentPath ? `${currentPath}/${e.name}` : e.name));
		bulkActionRunning = true;
		bulkActionStatus = `restoring ${items.length} item${items.length === 1 ? '' : 's'}…`;
		try {
			const res = await fetch('/api/files/restore', {
				method: 'POST',
				headers: { 'Content-Type': 'application/json' },
				body: JSON.stringify({ items }),
			});
			if (!res.ok) {
				const data = await res.json().catch(() => ({}));
				alert(`Restore failed: ${data.error || res.statusText}`);
			}
		} catch (e) {
			alert(`Restore failed: ${e instanceof Error ? e.message : String(e)}`);
		}
		bulkActionRunning = false;
		bulkActionStatus = '';
		clearSelection();
		await browse(currentPath);
	}

	async function browse(path: string) {
		loading = true;
		// A drive plugged in since the last visit shows up at the top level.
		if (isAdmin && !path) loadExternalDrives();
		try {
			const res = await fetch(`/api/files/browse?path=${encodeURIComponent(path)}`);
			const data = await res.json();
			if (res.ok) {
				currentPath = data.path || '';
				entries = data.entries || [];
			}
		} catch { /* ignore */ }
		loading = false;
	}

	function navigateTo(entry: FileEntry) {
		if (entry.is_dir) {
			browse(currentPath ? `${currentPath}/${entry.name}` : entry.name);
		}
	}

	function goUp() {
		const parts = currentPath.split('/').filter(Boolean);
		parts.pop();
		browse(parts.join('/'));
	}

	function formatSize(bytes: number): string {
		if (bytes === 0) return '—';
		if (bytes < 1024) return `${bytes} B`;
		if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
		if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
		return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GiB`;
	}

	function formatDate(epoch: number): string {
		if (!epoch) return '—';
		return new Date(epoch * 1000).toLocaleString();
	}

	// Total a folder's apparent size on demand (server walks it with `du`).
	async function calcFolderSize(entry: FileEntry) {
		const path = currentPath ? `${currentPath}/${entry.name}` : entry.name;
		folderSizes = { ...folderSizes, [entry.name]: 'loading' };
		try {
			const res = await fetch(`/api/files/size?path=${encodeURIComponent(path)}`);
			const data = await res.json();
			if (res.ok && typeof data.size === 'number') {
				folderSizes = { ...folderSizes, [entry.name]: data.size };
			} else {
				folderSizes = { ...folderSizes, [entry.name]: 'error' };
				toastError(data.error || 'Could not total the folder');
			}
		} catch {
			folderSizes = { ...folderSizes, [entry.name]: 'error' };
			toastError('Could not total the folder');
		}
	}

	const breadcrumbs = $derived.by(() => {
		const parts = currentPath.split('/').filter(Boolean);
		return parts.map((part, i) => ({
			label: i === 0 && part === EXTERNAL_PREFIX ? 'External drives' : part,
			path: parts.slice(0, i + 1).join('/'),
		}));
	});

	// True for top-level dirs (filesystems) — don't allow deleting them here
	const isRoot = $derived(currentPath.split('/').filter(Boolean).length === 0);

	function triggerUpload() {
		const input = document.createElement('input');
		input.type = 'file';
		input.multiple = true;
		input.onchange = async () => {
			if (!input.files?.length) return;
			const uploadPath = currentPath;
			for (const file of input.files) {
				await uploadFile(file, uploadPath);
			}
		};
		input.click();
	}

	function sendUpload(file: globalThis.File, path: string, overwrite: boolean): Promise<void> {
		uploadProgress = 0;
		const form = new FormData();
		form.append('file', file);
		const query = new URLSearchParams({ path });
		if (overwrite) query.set('overwrite', 'true');

		return new Promise<void>((resolve, reject) => {
			const xhr = new XMLHttpRequest();
			xhr.open('POST', `/api/files/upload?${query}`);
			// Cookie auth — XHR sends same-origin cookies automatically.
			xhr.upload.onprogress = (e) => {
				if (e.lengthComputable) uploadProgress = Math.round((e.loaded / e.total) * 100);
			};
			xhr.onload = () => {
				if (xhr.status >= 200 && xhr.status < 300) {
					resolve();
					return;
				}
				let message = 'Upload failed';
				let overwriteAllowed = false;
				try {
					const body = JSON.parse(xhr.responseText);
					if (typeof body?.error === 'string') message = body.error;
					overwriteAllowed = body?.overwrite_allowed === true;
				} catch {
					if (xhr.statusText) message = xhr.statusText;
				}
				reject(new FileUploadError(message, xhr.status, overwriteAllowed));
			};
			xhr.onerror = () => reject(new FileUploadError('Network error', 0));
			xhr.send(form);
		});
	}

	async function uploadFile(file: globalThis.File, uploadPath: string) {
		uploading = true;
		uploadName = file.name;

		try {
			try {
				await sendUpload(file, uploadPath, false);
			} catch (e) {
				if (!(e instanceof FileUploadError) || e.status !== 409 || !e.overwriteAllowed) throw e;
				const approved = await confirm(
					`Overwrite “${file.name}”?`,
					'A file with this name already exists. Replacing it cannot be undone.',
					{ confirmLabel: 'Overwrite', cancelLabel: 'Keep existing' },
				);
				if (!approved) return;
				await sendUpload(file, uploadPath, true);
			}
		} catch (e: unknown) {
			alert(e instanceof Error ? e.message : 'Upload failed');
		} finally {
			uploading = false;
			uploadProgress = 0;
			uploadName = '';
			await browse(currentPath);
		}
	}

	async function createDir() {
		if (!newDirName.trim()) { mkdirTried = true; return; }
		mkdirTried = false;
		const path = currentPath ? `${currentPath}/${newDirName.trim()}` : newDirName.trim();
		const res = await fetch(`/api/files/mkdir?path=${encodeURIComponent(path)}`, {
			method: 'POST',
		});
		if (!res.ok) {
			const data = await res.json();
			alert(data.error || 'Failed to create directory');
			return;
		}
		showMkdir = false;
		newDirName = '';
		mkdirTried = false;
		await browse(currentPath);
	}

	async function confirmDelete() {
		if (!deleteTarget) return;
		const path = currentPath ? `${currentPath}/${deleteTarget.name}` : deleteTarget.name;
		const res = await fetch(`/api/files?path=${encodeURIComponent(path)}`, {
			method: 'DELETE',
		});
		if (!res.ok) {
			const data = await res.json();
			alert(data.error || 'Failed to delete');
		}
		deleteTarget = null;
		await browse(currentPath);
	}

	function startRename(entry: FileEntry) {
		renameTarget = entry;
		renameValue = entry.name;
	}

	async function confirmRename() {
		if (!renameTarget) return;
		const newName = renameValue.trim();
		if (!newName || newName === renameTarget.name) {
			renameTried = true;
			return;
		}
		renameTried = false;
		if (newName.includes('/')) {
			alert('Name cannot contain slashes — use this directory only.');
			return;
		}
		const from = currentPath ? `${currentPath}/${renameTarget.name}` : renameTarget.name;
		const to = currentPath ? `${currentPath}/${newName}` : newName;
		const res = await fetch('/api/files/rename', {
			method: 'POST',
			headers: { 'Content-Type': 'application/json' },
			body: JSON.stringify({ from, to }),
		});
		if (!res.ok) {
			const data = await res.json().catch(() => ({}));
			alert(data.error || 'Failed to rename');
			return;
		}
		renameTarget = null;
		renameValue = '';
		renameTried = false;
		await browse(currentPath);
	}

	function startEdit() {
		if (!previewFile) return;
		editBuffer = previewText;
		editing = true;
	}

	function cancelEdit() {
		editing = false;
		editBuffer = '';
	}

	async function saveEdit() {
		if (!previewFile) return;
		editSaving = true;
		const path = currentPath ? `${currentPath}/${previewFile.name}` : previewFile.name;
		try {
			const res = await fetch(`/api/files/content?path=${encodeURIComponent(path)}`, {
				method: 'PUT',
				headers: { 'Content-Type': 'text/plain; charset=utf-8' },
				body: editBuffer,
			});
			if (!res.ok) {
				const data = await res.json().catch(() => ({}));
				alert(data.error || 'Failed to save');
				return;
			}
			previewText = editBuffer;
			editing = false;
			// Refresh the listing so the modified timestamp updates.
			await browse(currentPath);
		} finally {
			editSaving = false;
		}
	}
</script>

<!-- Toolbar -->
<div class="mb-4 flex items-center justify-between gap-4">
	<div class="flex items-center gap-1 text-sm font-mono">
		<button class="text-muted-foreground hover:text-foreground transition-colors" onclick={() => browse('')}>
			/fs
		</button>
		{#each breadcrumbs as crumb}
			<span class="text-muted-foreground/50">/</span>
			<button class="text-muted-foreground hover:text-foreground transition-colors" onclick={() => browse(crumb.path)}>
				{crumb.label}
			</button>
		{/each}
	</div>
	<div class="flex items-center gap-2">
		{#if currentPath}
			<Button variant="outline" size="sm" onclick={goUp}>
				<ArrowUp size={14} class="mr-1" /> Up
			</Button>
		{/if}
		{#if !isRoot && !inExternal}
			<Button variant="outline" size="sm" onclick={triggerUpload} disabled={uploading}>
				<Upload size={14} class="mr-1" /> Upload
			</Button>
		{/if}
		{#if !isRoot && !inExternal}
			<Button variant="outline" size="sm" onclick={() => { showMkdir = true; newDirName = ''; }}>
				<FolderPlus size={14} class="mr-1" /> New Folder
			</Button>
		{/if}
		<label class="flex cursor-pointer items-center gap-1.5 text-xs text-muted-foreground">
			<input type="checkbox" bind:checked={showHidden} class="h-3.5 w-3.5" />
			Show hidden
		</label>
	</div>
</div>

<!-- Bulk action bar (visible only when at least one row is selected) -->
{#if inSnapshot}
	<div class="mb-3 flex items-start gap-2 rounded-md border border-sky-500/30 bg-sky-500/10 px-3 py-2 text-sm text-sky-300">
		<RotateCcw size={16} class="mt-0.5 shrink-0" />
		<span>
			You're viewing a <span class="font-medium">read-only snapshot</span>. Select files or folders and click
			<span class="font-medium">Restore</span> to copy them back over the live subvolume — this overwrites the
			current version. Files created after the snapshot are left in place.
		</span>
	</div>
{/if}

{#if inExternal}
	<div class="mb-3 flex items-start gap-2 rounded-md border border-sky-500/30 bg-sky-500/10 px-3 py-2 text-sm text-sky-300">
		<HardDrive size={16} class="mt-0.5 shrink-0" />
		<span>
			You're viewing an <span class="font-medium">external drive</span>, mounted read-only. Select files or folders
			and click <span class="font-medium">Copy</span> to bring them into a filesystem. Eject it from the top level of
			Files before unplugging.
		</span>
	</div>
{/if}

{#if selected.size > 0 && !isRoot}
	<div class="mb-3 flex items-center gap-2 rounded-md border border-border bg-muted/30 px-3 py-2">
		<span class="text-sm font-medium">{selected.size} selected</span>
		<div class="ml-auto flex items-center gap-2">
			{#if inExternal}
				<Button size="sm" variant="outline" onclick={() => openPicker(selectedEntries(), 'copy')} disabled={bulkActionRunning}>
					<Copy size={14} class="mr-1" /> Copy
				</Button>
			{:else if inSnapshot}
				<Button size="sm" onclick={() => restoreConfirm = true} disabled={bulkActionRunning}>
					<RotateCcw size={14} class="mr-1" /> Restore
				</Button>
				<Button size="sm" variant="outline" onclick={() => openPicker(selectedEntries(), 'copy')} disabled={bulkActionRunning}>
					<Copy size={14} class="mr-1" /> Copy
				</Button>
			{:else}
				<Button size="sm" variant="outline" onclick={() => openPicker(selectedEntries(), 'copy')} disabled={bulkActionRunning}>
					<Copy size={14} class="mr-1" /> Copy
				</Button>
				<Button size="sm" variant="outline" onclick={() => openPicker(selectedEntries(), 'move')} disabled={bulkActionRunning}>
					<FolderInput size={14} class="mr-1" /> Move
				</Button>
				<Button size="sm" variant="destructive" onclick={() => bulkDeleteConfirm = true} disabled={bulkActionRunning}>
					<Trash2 size={14} class="mr-1" /> Delete
				</Button>
			{/if}
			<Button size="sm" variant="ghost" onclick={clearSelection} disabled={bulkActionRunning}>
				Clear
			</Button>
		</div>
	</div>
{/if}

<!-- Bulk action progress strip -->
{#if bulkActionRunning}
	<div class="mb-3 rounded-md border border-border bg-muted/20 px-3 py-2 text-sm text-muted-foreground">
		{bulkActionStatus || 'Working…'}
	</div>
{/if}

<!-- Copy jobs -->
{#each visibleCopyJobs as job (job.id)}
	{const progress = $derived(job.progress)}
	<div class="mb-3 rounded-md border border-border px-3 py-2 text-sm">
		<div class="flex items-center gap-2">
			{#if job.state === 'running'}
				<Loader2 size={14} class="shrink-0 animate-spin text-muted-foreground" />
			{:else if job.state === 'succeeded'}
				<Check size={14} class="shrink-0 text-green-500" />
			{/if}
			<span class="min-w-0 flex-1 truncate font-mono" title={job.target}>{copyJobTitle(job)}</span>
			{#if progress}
				<span class="shrink-0 tabular-nums text-muted-foreground">
					{formatSize(progress.bytes_done)} / {formatSize(progress.bytes_total)}
				</span>
			{/if}
			{#if job.state !== 'running'}
				<Button size="sm" variant="ghost" onclick={() => dismissCopyJob(job.id)}>Dismiss</Button>
			{/if}
		</div>
		{#if job.state === 'running' && progress}
			<div class="mt-2 h-2 w-full overflow-hidden rounded-full bg-muted">
				<div
					class="h-full rounded-full bg-primary transition-all"
					style="width: {progress.bytes_total > 0 ? Math.min(100, (progress.bytes_done / progress.bytes_total) * 100) : 0}%"
				></div>
			</div>
			{#if progress.current}
				<div class="mt-1 truncate font-mono text-xs text-muted-foreground" title={progress.current}>{progress.current}</div>
			{/if}
		{/if}
		{#if progress && progress.error_count > 0}
			<details class="mt-1 text-xs text-red-400">
				<summary class="cursor-pointer">{progress.error_count} {progress.error_count === 1 ? 'error' : 'errors'}</summary>
				<ul class="mt-1 space-y-0.5">
					{#each progress.errors as error, i (i)}
						<li class="break-all font-mono">{error}</li>
					{/each}
					{#if progress.error_count > progress.errors.length}
						<li>…and {progress.error_count - progress.errors.length} more</li>
					{/if}
				</ul>
			</details>
		{/if}
	</div>
{/each}

<!-- Upload progress -->
{#if uploading}
	<div class="mb-4 rounded-md border border-border p-3">
		<div class="mb-1 flex items-center justify-between text-sm">
			<span class="text-muted-foreground">Uploading <span class="font-mono">{uploadName}</span></span>
			<span class="tabular-nums">{uploadProgress}%</span>
		</div>
		<div class="h-2 w-full overflow-hidden rounded-full bg-muted">
			<div class="h-full rounded-full bg-primary transition-all" style="width: {uploadProgress}%"></div>
		</div>
	</div>
{/if}

<!-- New folder inline -->
{#if showMkdir}
	<div class="mb-4 flex items-center gap-2">
		<input type="text" bind:value={newDirName} placeholder="Folder name"
			class="h-9 w-64 rounded-md border border-input bg-transparent px-3 text-sm {requiredFieldCls(!newDirName.trim(), mkdirTried)}"
			onkeydown={(e) => { if (e.key === 'Enter') createDir(); if (e.key === 'Escape') showMkdir = false; }} />
		<Button size="sm" onclick={createDir}>Create</Button>
		<Button variant="secondary" size="sm" onclick={() => showMkdir = false}>Cancel</Button>
	</div>
{/if}

<!-- External drives (admins, top level only) -->
{#if isRoot && isAdmin && externalDrives.length > 0}
	<div class="mb-4 rounded-md border border-border">
		<div class="border-b border-border px-3 py-2 text-sm font-semibold">External drives</div>
		{#each externalDrives as drive (drive.name)}
			<div class="flex flex-wrap items-center gap-x-3 gap-y-1 border-b border-border px-3 py-2 text-sm last:border-b-0">
				<HardDrive size={16} class="shrink-0 text-muted-foreground" />
				<div class="min-w-0 flex-1">
					<div class="truncate font-medium">{drive.label || drive.model || drive.name}</div>
					<div class="truncate text-xs text-muted-foreground">
						{#if drive.device}
							{drive.device} · {drive.fs_type} · {formatSize(drive.size_bytes)}{drive.transport ? ` · ${drive.transport.toUpperCase()}` : ''}
						{:else}
							Unplugged without ejecting · {drive.fs_type}
						{/if}
					</div>
				</div>
				{#if drive.mounted}
					{#if drive.device}
						<Button size="sm" variant="outline" onclick={() => browse(`${EXTERNAL_PREFIX}/${drive.name}`)}>Open</Button>
					{/if}
					<Button size="sm" variant="outline" onclick={() => ejectExternal(drive)} disabled={externalBusy === drive.name}>Eject</Button>
				{:else}
					<Button size="sm" variant="outline" onclick={() => mountExternal(drive)} disabled={externalBusy === drive.name}>Mount</Button>
				{/if}
			</div>
		{/each}
	</div>
{/if}

<!-- File listing -->
{#if loading}
	<p class="text-muted-foreground">Loading...</p>
{:else if visibleEntries.length === 0}
	<div class="flex flex-col items-center justify-center py-12 text-center">
		<p class="text-muted-foreground">{currentPath ? 'Empty directory' : 'No filesystems mounted.'}</p>
		{#if !currentPath}
			<Button size="sm" class="mt-2" onclick={() => goto('/filesystems')}>Filesystems</Button>
		{/if}
	</div>
{:else}
	<table class="w-full text-sm">
		<thead>
			<tr>
				{#if !isRoot}
					<th class="w-10 border-b-2 border-border p-3">
						<input
							type="checkbox"
							class="h-3.5 w-3.5"
							aria-label="Select all"
							checked={selected.size > 0 && selected.size === visibleEntries.length}
							indeterminate={selected.size > 0 && selected.size < visibleEntries.length}
							onchange={toggleSelectAll} />
					</th>
				{/if}
				<SortTh label="Name" active={sortKey === 'name'} dir={sortDir} onclick={() => toggleSort('name')} />
				<SortTh label="Size" active={sortKey === 'size'} dir={sortDir} onclick={() => toggleSort('size')} align="right" />
				<SortTh label="Modified" active={sortKey === 'modified'} dir={sortDir} onclick={() => toggleSort('modified')} align="right" />
				{#if !isRoot}
					<th class="w-10 border-b-2 border-border"></th>
				{/if}
			</tr>
		</thead>
		<tbody>
			{#each visibleEntries as entry}
				<tr class="border-b border-border hover:bg-muted/30 transition-colors group {isSelected(entry.name) ? 'bg-muted/20' : ''}">
					{#if !isRoot}
						<td class="p-3">
							<input
								type="checkbox"
								class="h-3.5 w-3.5"
								aria-label={`Select ${entry.name}`}
								checked={isSelected(entry.name)}
								onchange={() => toggleSelected(entry.name)} />
						</td>
					{/if}
					<td class="p-3">
						{#if entry.is_dir}
							<button class="flex items-center gap-2 hover:text-primary transition-colors" onclick={() => navigateTo(entry)}>
								<FolderOpen size={16} class="text-yellow-500 shrink-0" />
								<span class="font-medium">{entry.name}</span>
							</button>
						{:else}
							{const cat = $derived(fileCategory(entry.name))}
							<button class="flex items-center gap-2 hover:text-primary transition-colors text-left" onclick={() => openPreview(entry)}>
								{#if cat === 'image'}
									<Image size={16} class="text-blue-400 shrink-0" />
								{:else if cat === 'video'}
									<Film size={16} class="text-purple-400 shrink-0" />
								{:else if cat === 'audio'}
									<Music size={16} class="text-green-400 shrink-0" />
								{:else if cat === 'pdf' || cat === 'text'}
									<FileText size={16} class="text-orange-400 shrink-0" />
								{:else}
									<File size={16} class="text-muted-foreground shrink-0" />
								{/if}
								<span class={isPreviewable(entry) ? '' : 'text-foreground'}>{entry.name}</span>
							</button>
						{/if}
					</td>
					<td class="p-3 text-right text-muted-foreground tabular-nums">
						{#if !entry.is_dir}
							{formatSize(entry.size)}
						{:else if typeof folderSizes[entry.name] === 'number'}
							{folderSizes[entry.name] === 0 ? 'Empty' : formatSize(folderSizes[entry.name] as number)}
						{:else if folderSizes[entry.name] === 'loading'}
							<Loader2 size={14} class="inline animate-spin" />
						{:else}
							—
						{/if}
					</td>
					<td class="p-3 text-right text-muted-foreground text-xs tabular-nums">{formatDate(entry.modified)}</td>
					{#if !isRoot}
						<td class="p-3 text-right">
							<div class="file-row-actions flex items-center justify-end gap-2 transition-opacity">
								{#if entry.is_dir}
									<button
										class="text-muted-foreground/40 hover:text-foreground transition-colors"
										onclick={() => calcFolderSize(entry)}
										disabled={folderSizes[entry.name] === 'loading'}
										aria-label={`Calculate size for ${entry.name}`}
										title="Calculate size">
										<Calculator size={14} />
									</button>
								{/if}
								{#if !entry.is_dir}
									<a
										href={contentUrl(entry)}
										download={entry.name}
										class="text-muted-foreground/40 hover:text-foreground transition-colors"
										aria-label={`Download ${entry.name}`}
										title="Download">
										<Download size={14} />
									</a>
								{/if}
								{#if canCreateGuestShares && !inExternal}
									<button
										class="text-muted-foreground/40 hover:text-foreground transition-colors"
										onclick={() => openShare(entry)}
										aria-label={`Create guest share for ${entry.name}`}
										title="Create guest share link">
										<Share2 size={14} />
									</button>
								{/if}
								{#if !inExternal}
								<button
									class="text-muted-foreground/40 hover:text-foreground transition-colors"
									onclick={() => startRename(entry)}
									aria-label={`Rename ${entry.name}`}
									title="Rename">
									<Pencil size={14} />
								</button>
								{/if}
								<button
									class="text-muted-foreground/40 hover:text-foreground transition-colors"
									onclick={() => openPicker([entry], 'copy')}
									aria-label={`Copy ${entry.name}`}
									title="Copy to…">
									<Copy size={14} />
								</button>
								{#if !inExternal}
								<button
									class="text-muted-foreground/40 hover:text-foreground transition-colors"
									onclick={() => openPicker([entry], 'move')}
									aria-label={`Move ${entry.name}`}
									title="Move to…">
									<FolderInput size={14} />
								</button>
								<button
									class="text-muted-foreground/40 hover:text-destructive transition-colors"
									onclick={() => deleteTarget = entry}
									aria-label={`Delete ${entry.name}`}
									title="Delete">
									<Trash2 size={14} />
								</button>
								{/if}
							</div>
						</td>
					{/if}
				</tr>
			{/each}
		</tbody>
	</table>
{/if}

<!-- Rename modal -->
{#if renameTarget}
	<div class="fixed inset-0 z-50 flex items-center justify-center bg-black/60 backdrop-blur-sm">
		<Card class="w-full max-w-sm">
			<CardContent class="pt-6">
				<h3 class="mb-2 text-lg font-semibold">Rename {renameTarget.is_dir ? 'folder' : 'file'}</h3>
				<p class="mb-3 text-sm text-muted-foreground">
					New name for <span class="font-mono font-medium text-foreground">{renameTarget.name}</span>:
				</p>
				<!-- svelte-ignore a11y_autofocus -->
				<input
					type="text"
					bind:value={renameValue}
					class="mb-4 h-9 w-full rounded-md border border-input bg-transparent px-3 text-sm font-mono {requiredFieldCls(!renameValue.trim() || renameValue === renameTarget.name, renameTried)}"
					onkeydown={(e) => { if (e.key === 'Enter') confirmRename(); if (e.key === 'Escape') renameTarget = null; }}
					autofocus
				/>
				<div class="flex gap-2">
					<Button onclick={confirmRename}>Rename</Button>
					<Button variant="secondary" onclick={() => { renameTarget = null; renameValue = ''; }}>Cancel</Button>
				</div>
			</CardContent>
		</Card>
	</div>
{/if}

<!-- Delete confirmation -->
{#if deleteTarget}
	<div class="fixed inset-0 z-50 flex items-center justify-center bg-black/60 backdrop-blur-sm">
		<Card class="w-full max-w-sm">
			<CardContent class="pt-6">
				<h3 class="mb-2 text-lg font-semibold">Delete {deleteTarget.is_dir ? 'folder' : 'file'}</h3>
				<p class="mb-4 text-sm text-muted-foreground">
					{#if deleteTarget.is_dir}
						Delete <span class="font-mono font-medium text-foreground">{deleteTarget.name}</span> and all its contents? This cannot be undone.
					{:else}
						Delete <span class="font-mono font-medium text-foreground">{deleteTarget.name}</span>? This cannot be undone.
					{/if}
				</p>
				<div class="flex gap-2">
					<Button variant="destructive" onclick={confirmDelete}>Delete</Button>
					<Button variant="secondary" onclick={() => deleteTarget = null}>Cancel</Button>
				</div>
			</CardContent>
		</Card>
	</div>
{/if}

<!-- Guest share creation -->
{#if shareTarget}
	<div class="fixed inset-0 z-50 flex items-center justify-center bg-black/60 backdrop-blur-sm">
		<Card class="w-full max-w-md">
			<CardContent class="pt-6">
				{#if shareUrl}
					<h3 class="mb-2 text-lg font-semibold">Share link ready</h3>
					<p class="mb-3 text-sm text-muted-foreground">
						Copy it now — for security it can't be shown again. Manage or revoke it later under
						<a href="/sharing#guest" class="underline">Guest Shares</a>.
					</p>
					<div class="mb-4 flex items-center gap-2">
						<input
							class="h-9 w-full rounded-md border border-input bg-transparent px-3 font-mono text-xs"
							readonly
							value={shareUrl} />
						<Button variant="secondary" size="sm" onclick={copyShareUrl}>
							{#if shareCopied}<Check size={14} class="mr-1" /> Copied{:else}<Copy size={14} class="mr-1" /> Copy{/if}
						</Button>
					</div>
					<div class="flex justify-end">
						<Button onclick={() => (shareTarget = null)}>Done</Button>
					</div>
				{:else}
					<h3 class="mb-1 text-lg font-semibold">Share {shareTarget.is_dir ? 'folder' : 'file'}</h3>
					<p class="mb-4 text-sm text-muted-foreground">
						Create a public link to <span class="font-mono font-medium text-foreground">{shareTarget.name}</span>.
					</p>

					<div class="mb-4">
						<label for="share-expiry" class="text-sm font-medium">Expires</label>
						<select
							id="share-expiry"
							bind:value={shareExpiry}
							class="mt-1 h-9 w-full rounded-md border border-input bg-transparent px-3 text-sm">
							<option value="1">In 1 day</option>
							<option value="7">In 7 days</option>
							<option value="30">In 30 days</option>
							<option value="0">Never</option>
						</select>
					</div>

					<div class="mb-4">
						<label for="share-password" class="text-sm font-medium">Password <span class="text-muted-foreground">(optional)</span></label>
						<input
							id="share-password"
							type="password"
							autocomplete="new-password"
							bind:value={sharePassword}
							placeholder="No password"
							class="mt-1 h-9 w-full rounded-md border border-input bg-transparent px-3 text-sm" />
					</div>

					<div class="mb-4">
						<label for="share-maxdl" class="text-sm font-medium">Download limit <span class="text-muted-foreground">(optional)</span></label>
						<input
							id="share-maxdl"
							type="number"
							min="1"
							bind:value={shareMaxDownloads}
							placeholder="Unlimited"
							class="mt-1 h-9 w-full rounded-md border border-input bg-transparent px-3 text-sm" />
					</div>

					<div class="mb-4">
						<label for="share-note" class="text-sm font-medium">Note <span class="text-muted-foreground">(optional)</span></label>
						<input
							id="share-note"
							bind:value={shareNote}
							placeholder="For your reference"
							class="mt-1 h-9 w-full rounded-md border border-input bg-transparent px-3 text-sm" />
					</div>
					{#if shareError}
						<p class="mb-4 rounded-md border border-destructive/30 bg-destructive/5 px-3 py-2 text-sm text-destructive" role="alert">{shareError}</p>
					{/if}

					<div class="flex justify-end gap-2">
						<Button variant="secondary" onclick={() => (shareTarget = null)} disabled={shareBusy}>Cancel</Button>
						<Button onclick={createShare} disabled={shareBusy}>{shareBusy ? 'Creating…' : 'Create link'}</Button>
					</div>
				{/if}
			</CardContent>
		</Card>
	</div>
{/if}

<!-- File preview modal -->
{#if previewFile}
	{const cat = $derived(fileCategory(previewFile.name))}
	<div class="fixed inset-0 z-50 flex items-center justify-center bg-black/80 backdrop-blur-sm" role="button" tabindex="-1" onclick={() => { if (!editing) previewFile = null; }} onkeydown={(e) => { if (e.key === 'Escape' && !editing) previewFile = null; }}>
		<div class="relative flex flex-col max-w-[90vw] max-h-[90vh] rounded-lg border border-border bg-[#0f1117] shadow-2xl" role="presentation" onclick={(e) => e.stopPropagation()} onkeydown={(e) => e.stopPropagation()}>
			<!-- Header -->
			<div class="shrink-0 flex items-center justify-between px-4 py-2 border-b border-border">
				<span class="text-sm font-semibold text-white font-mono">{previewFile.name}{editing ? ' (editing)' : ''}</span>
				<div class="flex items-center gap-2">
					{#if cat === 'text' && !isRoot && !inExternal}
						{#if editing}
							<Button size="xs" onclick={saveEdit} disabled={editSaving}>
								{editSaving ? 'Saving…' : 'Save'}
							</Button>
							<Button variant="ghost" size="xs" onclick={cancelEdit} disabled={editSaving} class="text-white hover:text-white/80">
								Cancel
							</Button>
						{:else}
							<button
								class="inline-flex items-center gap-1 rounded px-2 py-1 text-xs text-muted-foreground hover:text-foreground transition-colors"
								onclick={startEdit}
								title="Edit this file in the browser">
								<Pencil size={12} /> Edit
							</button>
						{/if}
					{/if}
					<a
						href={contentUrl(previewFile)}
						download={previewFile.name}
						class="inline-flex items-center gap-1 rounded px-2 py-1 text-xs text-muted-foreground hover:text-foreground transition-colors">
						<Download size={12} /> Download
					</a>
					<Button variant="ghost" size="xs" onclick={() => { if (!editing) previewFile = null; }} disabled={editing} class="text-white hover:text-white/80">
						Close
					</Button>
				</div>
			</div>

			<!-- Content -->
			<!-- Tall media properties must start at the scroll origin, not above it. -->
			<div class="flex-1 overflow-auto p-4 {cat === 'video' || cat === 'audio' ? 'min-h-0' : 'flex items-center justify-center min-h-[200px]'}">
				{#if cat === 'image'}
					<img src={contentUrl(previewFile)} alt={previewFile.name} class="max-w-full max-h-[80vh] object-contain" />
				{:else if cat === 'video' || cat === 'audio'}
					{#key contentUrl(previewFile)}
						<div class="dark w-[80vw] max-w-4xl text-foreground"><MediaPreview url={contentUrl(previewFile)} name={previewFile.name} mediaKind={cat} /></div>
					{/key}
				{:else if cat === 'pdf'}
					<iframe src={contentUrl(previewFile)} class="w-full h-[80vh]" title={previewFile.name}></iframe>
				{:else if cat === 'text'}
					{#if editing}
						<textarea
							bind:value={editBuffer}
							spellcheck="false"
							class="w-[80vw] max-w-3xl h-[70vh] resize-none rounded-md border border-input bg-background p-3 text-xs text-foreground font-mono"
							disabled={editSaving}
						></textarea>
					{:else}
						<pre class="w-full max-h-[80vh] overflow-auto text-xs text-green-400 font-mono whitespace-pre-wrap p-4">{previewText || 'Loading...'}</pre>
					{/if}
				{/if}
			</div>
		</div>
	</div>
{/if}

<!-- Bulk delete confirm modal -->
{#if restoreConfirm}
	<div class="fixed inset-0 z-50 flex items-center justify-center bg-black/60 backdrop-blur-sm">
		<Card class="w-full max-w-md">
			<CardContent class="pt-6">
				<h3 class="mb-2 text-lg font-semibold">Restore {selected.size} item{selected.size === 1 ? '' : 's'} from snapshot?</h3>
				<p class="mb-4 text-sm text-muted-foreground">
					This copies the selected item{selected.size === 1 ? '' : 's'} from the snapshot back over the live
					subvolume, <span class="font-medium text-foreground">overwriting the current version</span>. Files
					created after the snapshot are left in place. This can't be undone — take a snapshot first if you want a way back.
				</p>
				<div class="flex gap-2">
					<Button onclick={runRestore}>Restore {selected.size}</Button>
					<Button variant="secondary" onclick={() => restoreConfirm = false}>Cancel</Button>
				</div>
			</CardContent>
		</Card>
	</div>
{/if}

{#if bulkDeleteConfirm}
	<div class="fixed inset-0 z-50 flex items-center justify-center bg-black/60 backdrop-blur-sm">
		<Card class="w-full max-w-sm">
			<CardContent class="pt-6">
				<h3 class="mb-2 text-lg font-semibold">Delete {selected.size} item{selected.size === 1 ? '' : 's'}?</h3>
				<p class="mb-4 text-sm text-muted-foreground">
					This cannot be undone. Directories are removed with their contents.
				</p>
				<div class="flex gap-2">
					<Button variant="destructive" onclick={runBulkDelete}>Delete {selected.size}</Button>
					<Button variant="secondary" onclick={() => bulkDeleteConfirm = false}>Cancel</Button>
				</div>
			</CardContent>
		</Card>
	</div>
{/if}

<!-- Copy / Move destination picker -->
<PathPicker
	open={pickerOpen}
	initialPath={currentPath}
	title={pickerMode === 'copy'
		? `Copy ${pickerTargets.length} item${pickerTargets.length === 1 ? '' : 's'} to…`
		: `Move ${pickerTargets.length} item${pickerTargets.length === 1 ? '' : 's'} to…`}
	onPick={runPickerAction}
	onClose={() => { pickerOpen = false; pickerTargets = []; }}
/>

<style>
	@media (hover: hover) and (pointer: fine) and (min-width: 768px) {
		.group .file-row-actions {
			opacity: 0;
		}

		.group:hover .file-row-actions,
		.group:focus-within .file-row-actions {
			opacity: 1;
		}
	}
</style>
