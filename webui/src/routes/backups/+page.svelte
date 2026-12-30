<script lang="ts">
	import { onMount, onDestroy } from 'svelte';
	import { page } from '$app/state';
	import { getClient } from '$lib/client';
	import { withToast } from '$lib/toast.svelte';
	import { confirm } from '$lib/confirm.svelte';
	import { requiredFieldCls } from '$lib/utils';
	import { formatBytes } from '$lib/format';
	import type { BackupProfile, BackupSnapshot, BackupStatus, BackupJob, BackupScheduleEntry, SecretsStatus, Subvolume, Filesystem, SecureBootReadinessReport } from '$lib/types';
	import { Button } from '$lib/components/ui/button';
	import { Card, CardContent } from '$lib/components/ui/card';
	import { Input } from '$lib/components/ui/input';
	import { Label } from '$lib/components/ui/label';
	import { Badge } from '$lib/components/ui/badge';
	import * as Dialog from '$lib/components/ui/dialog';
	import PathPicker from '$lib/components/PathPicker.svelte';
	import { CORE_RECOVERY_SOURCES, RECOVERY_BACKUP_CHANGED_EVENT, SECURE_BOOT_RECOVERY_SOURCE } from '$lib/recoveryBackup';
	import { FolderOpen } from '@lucide/svelte';

	const client = getClient();
	let profiles: BackupProfile[] = $state([]);
	let loading = $state(true);
	let showCreate = $state(false);
	let isAdmin = $state(false);
	let canOperateBackups = $state(false);
	let secureBootKeysAvailable = $state(false);
	const recoverySources = $derived([
		...CORE_RECOVERY_SOURCES,
		...(secureBootKeysAvailable
			? [SECURE_BOOT_RECOVERY_SOURCE]
			: []),
	]);
	let backupStatus: BackupStatus | null = $state(null);
	let scheduleEntries: Record<string, BackupScheduleEntry> = $state({});
	let viewRunLogProfile: BackupProfile | null = $state(null);
	let runLogOutput = $state('');
	let runLogLoading = $state(false);
	let runLogPoll: ReturnType<typeof setTimeout> | null = null;
	let runLogRequest = 0;
	let backupStateRequest = 0;
	let pageActive = true;
	/** Loaded once on mount from backup.secrets_status — drives the
	 * small status pill near the page header. `null` means the
	 * status hasn't been fetched yet (briefly during initial load) or
	 * the call failed entirely. */
	let secretsStatus: SecretsStatus | null = $state(null);

	type SchedulePreset = 'hourly' | 'daily' | 'weekly' | 'custom';

	// Create form
	let newName = $state('');
	let newSources = $state('');
	/** Has Create been clicked at least once on this open form? Gates
	 * the amber required-field decoration so the form opens clean. */
	let createTried = $state(false);
	let newTargetType: 'local' | 's3' | 'sftp' | 'rest' | 'b2' = $state('local');
	let newLocalPath = $state('');
	let newS3Endpoint = $state(''); let newS3Region = $state(''); let newS3Bucket = $state(''); let newS3Key = $state(''); let newS3Secret = $state('');
	let newSftpHost = $state(''); let newSftpUser = $state(''); let newSftpPath = $state(''); let newSftpPort = $state('');
	let newRestUrl = $state(''); let newRestUser = $state(''); let newRestPassword = $state('');
	let newB2Bucket = $state(''); let newB2BucketId = $state(''); let newB2Id = $state(''); let newB2Key = $state('');
	/** PEM CA cert text the operator wants this profile to trust on top
	 * of the system roots. Shown only for network targets — the local
	 * backend doesn't speak TLS, so the field is irrelevant there. */
	let newTrustedCacert = $state('');
	let newPassword = $state('');
	let newSchedule = $state('0 3 * * *');
	let newKeepLast = $state('7');
	let newKeepDaily = $state('7');
	let newKeepWeekly = $state('4');
	let newKeepMonthly = $state('6');
	let newKeepYearly = $state('2');

	// Source picker data
	let subvolumes: Subvolume[] = $state([]);
	let filesystems: Filesystem[] = $state([]);
	let selectedSources: Set<string> = $state(new Set());
	let schedulePreset: SchedulePreset = $state('daily');

	// Whether the host-path picker dialog is open for the create form
	// (true) or the edit form (the profile id whose modal is showing).
	let createPickerOpen = $state(false);
	let editPickerOpen = $state(false);

	/** Reset every create-form field to its declared default. Previously
	 * the post-create handler only cleared name/sources/password, so
	 * target credentials (S3 keys, SFTP host, B2 secret, …) and the
	 * retention spec leaked between successive profile creations. One
	 * source of truth here keeps the declared defaults and the reset
	 * in sync. */
	function resetCreateForm() {
		newName = '';
		newSources = '';
		createTried = false;
		newTargetType = 'local';
		newLocalPath = '';
		newS3Endpoint = '';
		newS3Region = '';
		newS3Bucket = '';
		newS3Key = '';
		newS3Secret = '';
		newSftpHost = '';
		newSftpUser = '';
		newSftpPath = '';
		newSftpPort = '';
		newRestUrl = '';
		newRestUser = '';
		newRestPassword = '';
		newB2Bucket = '';
		newB2BucketId = '';
		newB2Id = '';
		newB2Key = '';
		newTrustedCacert = '';
		newPassword = '';
		newSchedule = '0 3 * * *';
		newKeepLast = '7';
		newKeepDaily = '7';
		newKeepWeekly = '4';
		newKeepMonthly = '6';
		newKeepYearly = '2';
		selectedSources = new Set();
		schedulePreset = 'daily';
	}

	async function loadSourceData() {
		try {
			[subvolumes, filesystems] = await Promise.all([
				client.call<Subvolume[]>('subvolume.list'),
				client.call<Filesystem[]>('fs.list'),
			]);
		} catch { /* ignore */ }
	}

	async function loadRecoveryContext() {
		try {
			const identity = await client.call<{ role: string; scoped: boolean }>('auth.me');
			isAdmin = identity.role === 'admin' && !identity.scoped;
			canOperateBackups = !identity.scoped && (identity.role === 'admin' || identity.role === 'operator');
		} catch {
			isAdmin = false;
			canOperateBackups = false;
			return;
		}
		if (!isAdmin) return;
		try {
			const readiness = await client.call<SecureBootReadinessReport>('system.secure_boot.readiness');
			secureBootKeysAvailable = readiness.sbctl_keys_already_generated;
		} catch { /* Secure Boot is optional. */ }
	}

	function toggleSource(path: string) {
		const s = new Set(selectedSources);
		if (s.has(path)) s.delete(path); else s.add(path);
		selectedSources = s;
		// Preserve any typed-in or browse-added paths that aren't part
		// of a checkbox row, so toggling a checkbox doesn't wipe them.
		const knownPaths = new Set<string>([
			...recoverySources.map(source => source.path),
			...filesystems.filter(f => f.mounted).map(f => `/fs/${f.name}`),
			...subvolumes.map(sv => `/fs/${sv.filesystem}/${sv.name}`),
		]);
		const extras = newSources
			.split(',')
			.map(p => p.trim())
			.filter(Boolean)
			.filter(p => !knownPaths.has(p) && !s.has(p));
		newSources = [...s, ...extras].join(', ');
	}

	/** Append a path to a comma-separated string, skipping if it's
	 * already present (compared with leading/trailing whitespace
	 * trimmed). */
	function appendPath(current: string, path: string): string {
		const parts = current.split(',').map(s => s.trim()).filter(Boolean);
		if (parts.includes(path)) return current;
		parts.push(path);
		return parts.join(', ');
	}

	/** Reverse of {@link applySchedulePreset}: figure out which preset
	 * chip should be highlighted for an existing cron string. Any
	 * non-canonical expression (including empty / "manual only")
	 * falls into Custom so the textarea stays visible and the
	 * operator can keep editing. */
	function derivePreset(cron: string): SchedulePreset {
		switch (cron.trim()) {
			case '0 * * * *': return 'hourly';
			case '0 3 * * *': return 'daily';
			case '0 2 * * 0': return 'weekly';
			default: return 'custom';
		}
	}

	function applySchedulePreset(preset: SchedulePreset) {
		schedulePreset = preset;
		switch (preset) {
			case 'hourly': newSchedule = '0 * * * *'; break;
			case 'daily': newSchedule = '0 3 * * *'; break;
			case 'weekly': newSchedule = '0 2 * * 0'; break;
			case 'custom': newSchedule = ''; break;
		}
	}

	function applyEditSchedulePreset(preset: SchedulePreset) {
		editSchedulePreset = preset;
		switch (preset) {
			case 'hourly': editSchedule = '0 * * * *'; break;
			case 'daily': editSchedule = '0 3 * * *'; break;
			case 'weekly': editSchedule = '0 2 * * 0'; break;
			// Custom keeps whatever cron the operator already had —
			// switching TO custom shouldn't clobber a working cron
			// string just because the operator clicked the chip.
			case 'custom': break;
		}
	}

	// Edit — target type + per-variant fields are siblings to the
	// create-form state. Distinct prefix so a wholesale rename to
	// shared helpers stays possible later if create + edit converge.
	let editId: string | null = $state(null);
	let editName = $state('');
	let editSources = $state('');
	let editSchedule = $state('');
	let editPassword = $state('');
	let editSchedulePreset: SchedulePreset = $state('custom');
	let editKeepLast = $state('');
	let editKeepDaily = $state('');
	let editKeepWeekly = $state('');
	let editKeepMonthly = $state('');
	let editKeepYearly = $state('');
	let editTargetType: 'local' | 's3' | 'sftp' | 'rest' | 'b2' = $state('local');
	let editLocalPath = $state('');
	let editS3Endpoint = $state(''); let editS3Region = $state(''); let editS3Bucket = $state(''); let editS3Key = $state(''); let editS3Secret = $state('');
	let editSftpHost = $state(''); let editSftpUser = $state(''); let editSftpPath = $state(''); let editSftpPort = $state('');
	let editRestUrl = $state(''); let editRestUser = $state(''); let editRestPassword = $state('');
	let editB2Bucket = $state(''); let editB2BucketId = $state(''); let editB2Id = $state(''); let editB2Key = $state('');
	let editTrustedCacert = $state('');
	/** Snapshot of the target shape at startEdit time, used to detect
	 * "operator changed the destination" so we can warn + reset
	 * repo_initialized. Computed by running the fields through
	 * `buildEditedTarget()` immediately after they're populated, so
	 * the comparison at save time is self-consistent: a save with no
	 * changes produces byte-identical JSON. Comparing against
	 * `JSON.stringify(p.target)` directly was wrong — the server
	 * shape includes redacted secret fields (`secret_key: "***"`,
	 * `account_key: "***"`) that `buildEditedTarget` omits when the
	 * operator hasn't typed a new secret, so every save fired the
	 * "Change backup target?" modal for S3/B2 profiles, and the
	 * Svelte 5 $state proxy made the comparison drift for local
	 * profiles too. */
	let editOriginalTargetJson = '';

	function startEdit(p: BackupProfile) {
		editId = p.id;
		editName = p.name;
		editSources = p.sources.join(', ');
		editSchedule = p.schedule ?? '';
		editSchedulePreset = derivePreset(editSchedule);
		// p.password comes back redacted as "***" or null; leave the
		// field empty and treat "operator typed nothing" as "keep
		// existing" at save time. Same applies to S3 / B2 secrets.
		editPassword = '';
		editKeepLast = (p.retention.keep_last ?? '').toString();
		editKeepDaily = (p.retention.keep_daily ?? '').toString();
		editKeepWeekly = (p.retention.keep_weekly ?? '').toString();
		editKeepMonthly = (p.retention.keep_monthly ?? '').toString();
		editKeepYearly = (p.retention.keep_yearly ?? '').toString();
		// Populate target-type fields from the existing target. Anything
		// secret comes back as "***" or null; leave it blank.
		editTargetType = p.target.type;
		editLocalPath = '';
		editS3Endpoint = ''; editS3Region = ''; editS3Bucket = ''; editS3Key = ''; editS3Secret = '';
		editSftpHost = ''; editSftpUser = ''; editSftpPath = ''; editSftpPort = '';
		editRestUrl = ''; editRestUser = ''; editRestPassword = '';
		editB2Bucket = ''; editB2BucketId = ''; editB2Id = ''; editB2Key = '';
		// Round-trip the existing CA cert PEM (engine sends it back
		// in cleartext — it's a public certificate, not a secret).
		editTrustedCacert = p.trusted_cacert ?? '';
		switch (p.target.type) {
			case 'local':
				editLocalPath = p.target.path;
				break;
			case 's3':
				editS3Endpoint = p.target.endpoint;
				editS3Region = p.target.region ?? '';
				editS3Bucket = p.target.bucket;
				editS3Key = p.target.access_key;
				break;
			case 'sftp':
				editSftpHost = p.target.host;
				editSftpUser = p.target.user;
				editSftpPath = p.target.path;
				editSftpPort = (p.target.port ?? '').toString();
				break;
			case 'rest':
				editRestUrl = p.target.url;
				editRestUser = p.target.username ?? '';
				break;
			case 'b2':
				editB2Bucket = p.target.bucket;
				editB2BucketId = p.target.bucket_id ?? '';
				editB2Id = p.target.account_id;
				break;
		}
		// Snapshot through buildEditedTarget so the save-time diff is
		// against the same shape the save would re-produce — not
		// against the server's redacted-secret-included shape.
		editOriginalTargetJson = JSON.stringify(buildEditedTarget());
	}

	/** Reconstruct the BackupTarget JSON from the edit-form fields,
	 * carrying forward redacted secret fields by omitting them — the
	 * backend's carry_forward_existing_secrets re-attaches the existing
	 * encrypted blob when the update body has neither plaintext nor
	 * encrypted set. */
	function buildEditedTarget(): BackupProfile['target'] {
		switch (editTargetType) {
			case 'local':
				return { type: 'local', path: editLocalPath };
			case 's3': {
				const t: BackupProfile['target'] = {
					type: 's3',
					endpoint: editS3Endpoint,
					bucket: editS3Bucket,
					access_key: editS3Key,
					region: editS3Region || null,
				} as BackupProfile['target'];
				if (editS3Secret) (t as { secret_key: string }).secret_key = editS3Secret;
				return t;
			}
			case 'sftp':
				return {
					type: 'sftp',
					host: editSftpHost,
					user: editSftpUser,
					path: editSftpPath,
					port: editSftpPort ? parseInt(editSftpPort) : null,
				} as BackupProfile['target'];
			case 'rest': {
				// Same secret-omission shape as S3/B2: only attach
				// `password` when the operator typed a new one in
				// the edit form. Omitting both `password` and
				// `password_encrypted` triggers
				// carry_forward_existing_secrets in the engine,
				// keeping the sealed blob from the previous save.
				const t: BackupProfile['target'] = {
					type: 'rest',
					url: editRestUrl,
					username: editRestUser || null,
				} as BackupProfile['target'];
				if (editRestPassword) (t as { password: string }).password = editRestPassword;
				return t;
			}
			case 'b2': {
				const t: BackupProfile['target'] = {
					type: 'b2',
					bucket: editB2Bucket,
					bucket_id: editB2BucketId,
					account_id: editB2Id,
				} as BackupProfile['target'];
				if (editB2Key) (t as { account_key: string }).account_key = editB2Key;
				return t;
			}
		}
	}

	async function saveEdit() {
		if (!editId) return;
		const profile = profiles.find(p => p.id === editId);
		if (!profile) return;

		const newTarget = buildEditedTarget();
		const targetChanged = JSON.stringify(newTarget) !== editOriginalTargetJson;

		// Pointing the profile at a different destination means the
		// previously-initialized rustic repo is on the old target;
		// the new target is empty. Warn the operator and reset
		// repo_initialized so the WebUI shows "Init Repo" + the
		// scheduler / Run Now path auto-inits on next use.
		if (targetChanged && profile.repo_initialized) {
			const ok = await confirm(
				'Change backup target?',
				'The repository at the OLD target stays where it is — this engine no longer knows about it. The NEW target will need to be initialized before the next backup runs (the Init Repo button will appear after save).',
			);
			if (!ok) return;
		}

		// Build the update payload without the (potentially redacted
		// "***") password from the existing profile — only re-include
		// password if the operator typed a new value. Same logic the
		// backend carry_forward_existing_secrets relies on: payload
		// omitting both `password` and `password_encrypted` ⇒ keep
		// what's already on disk.
		const { password: _drop, ...profileWithoutPassword } = profile;
		const updated: BackupProfile = {
			...profileWithoutPassword,
			name: editName,
			sources: editSources.split(',').map(s => s.trim()).filter(Boolean),
			schedule: editSchedule.trim() || null,
			retention: {
				keep_last: parseInt(editKeepLast) || null,
				keep_daily: parseInt(editKeepDaily) || null,
				keep_weekly: parseInt(editKeepWeekly) || null,
				keep_monthly: parseInt(editKeepMonthly) || null,
				keep_yearly: parseInt(editKeepYearly) || null,
			},
			target: newTarget,
		};
		if (editPassword) {
			updated.password = editPassword;
		}
		// Trusted CA is not a secret, so we always re-send the current
		// textarea value: empty ⇒ undefined ⇒ engine drops the cert
		// file on disk; non-empty ⇒ engine re-validates + re-writes it.
		updated.trusted_cacert = editTrustedCacert.trim() || undefined;

		// When the target changed, force a fresh init on the new
		// destination. Operator clicks Init Repo (or first scheduled
		// run auto-inits) to set up the rustic repo there.
		if (targetChanged) {
			updated.repo_initialized = false;
		}

		const result = await withToast(
			() => client.call<BackupProfile>('backup.profile.update', updated),
			'Profile updated'
		);
		if (result === undefined) return;
		editId = null;
		await refresh();
	}

	// Snapshots viewer
	let viewSnapshotsId: string | null = $state(null);
	let snapshots: BackupSnapshot[] = $state([]);
	let snapshotsLoading = $state(false);

	// Restore dialog
	let restoreSnapshot: BackupSnapshot | null = $state(null);
	let restoreProfileId: string | null = $state(null);
	let restoreFs = $state('');
	let restoreSubpath = $state('');
	let restoreAllowOverwrite = $state(false);

	function openRestore(profileId: string, snap: BackupSnapshot) {
		restoreProfileId = profileId;
		restoreSnapshot = snap;
		restoreFs = filesystems.find(f => f.mounted)?.name ?? '';
		restoreSubpath = '';
		restoreAllowOverwrite = false;
	}

	function closeRestore() {
		restoreSnapshot = null;
		restoreProfileId = null;
	}

	// Page-scoped handle for the post-runBackup status poll so onDestroy can
	// cancel it on SPA navigation — otherwise the 3-second interval keeps
	// running until the backup finishes server-side, which can be minutes.
	let runBackupPoll: ReturnType<typeof setInterval> | null = null;
	let backupStatePoll: ReturnType<typeof setInterval> | null = null;
	function stopRunBackupPoll() {
		if (runBackupPoll !== null) { clearInterval(runBackupPoll); runBackupPoll = null; }
	}

	/** Active backup jobs by profile id — populated by every call to
	 * startBackupJob, used to render a "Init in progress…", "Backing
	 * up…", "Checking…" badge inline with each profile. Cleared when
	 * the job terminates. */
	let activeJobs: Record<string, BackupJob> = $state({});
	let jobPollers: Record<string, ReturnType<typeof setInterval>> = {};

	function stopJobPoll(profileId: string) {
		const t = jobPollers[profileId];
		if (t !== undefined) {
			clearInterval(t);
			delete jobPollers[profileId];
		}
	}

	function stopAllJobPolls() {
		for (const id of Object.keys(jobPollers)) stopJobPoll(id);
	}

	async function refreshBackupState() {
		const request = ++backupStateRequest;
		try {
			const [nextProfiles, nextStatus, jobs, schedules] = await Promise.all([
				client.call<BackupProfile[]>('backup.profile.list'),
				client.call<BackupStatus>('backup.status'),
				client.call<BackupJob[]>('backup.jobs.list'),
				client.call<BackupScheduleEntry[]>('backup.schedule.list'),
			]);
			if (!pageActive || request !== backupStateRequest) return;
			profiles = nextProfiles;
			backupStatus = nextStatus;
			scheduleEntries = Object.fromEntries(schedules.map(entry => [entry.profile_id, entry]));
			for (const job of jobs) {
				if ((job.state === 'pending' || job.state === 'running') && !activeJobs[job.profile_id]) {
					rehydrateJobPolling(job);
				}
			}
		} catch { /* Keep the last known state during a transient disconnect. */ }
	}

	/** Attach a 2 s poll for an already-started job, updating the inline
	 * activeJobs badge until it terminates. Shared by startBackupJob,
	 * rehydrateJobPolling (jobs discovered server-side on mount), and
	 * startRestore — previously each of these carried its own copy of
	 * this loop. */
	function attachJobPoll(
		profileId: string,
		job: BackupJob,
		onSuccess?: () => Promise<void> | void,
	) {
		activeJobs[profileId] = job;
		stopJobPoll(profileId);
		jobPollers[profileId] = setInterval(async () => {
			try {
				const updated = await client.call<BackupJob>('backup.jobs.get', { id: job.id });
				activeJobs[profileId] = updated;
				if (updated.state === 'succeeded' || updated.state === 'failed') {
					stopJobPoll(profileId);
					if (updated.state === 'failed') {
						await withToast(
							() => Promise.reject({ message: updated.error ?? 'backup job failed' }),
							'',
						);
					}
					delete activeJobs[profileId];
					if (onSuccess) await onSuccess();
				}
			} catch {
				// Job entry was GC'd or engine disconnected — stop
				// polling rather than hammering a dead endpoint.
				stopJobPoll(profileId);
				delete activeJobs[profileId];
			}
		}, 2000);
	}

	/** Common path for backup.repo.init / backup.run / backup.repo.check:
	 * fire the RPC, then hand the returned BackupJob to attachJobPoll. On
	 * success calls onSuccess (typically a list refresh) so the operator
	 * sees the new repo_initialized / last_run state immediately. */
	async function startBackupJob(
		profileId: string,
		method: 'backup.repo.init' | 'backup.run' | 'backup.repo.check',
		startMessage: string,
		onSuccess?: () => Promise<void> | void,
	) {
		const job = await withToast(
			() => client.call<BackupJob>(method, { id: profileId }),
			startMessage,
		);
		if (!job) return;
		attachJobPoll(profileId, job, onSuccess);
	}

	/** Fire backup.restore and poll it to completion, reusing the same
	 * activeJobs badge + progress bar as the other backup jobs. */
	async function startRestore() {
		if (!restoreProfileId || !restoreSnapshot || !restoreFs) return;
		const sub = restoreSubpath.replace(/^\/+/, '').trim();
		const dest = sub ? `/fs/${restoreFs}/${sub}` : `/fs/${restoreFs}`;
		const profileId = restoreProfileId;
		const snapshotId = restoreSnapshot.id;
		const allow = restoreAllowOverwrite;
		closeRestore();
		const job = await withToast(
			() => client.call<BackupJob>('backup.restore', {
				id: profileId,
				snapshot_id: snapshotId,
				dest,
				allow_overwrite: allow,
			}),
			'Restore started',
		);
		if (!job) return;
		attachJobPoll(profileId, job, refresh);
	}

	onMount(async () => {
		await Promise.all([refresh(), loadRecoveryContext()]);
		if (!pageActive) return;
		loading = false;
		// Load filesystems (and subvolumes) up front rather than only when
		// the create form is opened — the restore dialog's destination
		// filesystem <select> needs this list too, and it may be reached
		// straight from Snapshots without ever opening Create.
		loadSourceData();
		// Fetch the at-rest secrets backend status (cheap RPC, runs a
		// systemd-creds probe round-trip server-side) and drop the
		// result into the page-header pill. Errors degrade silently
		// to "no pill" — better no badge than a misleading one.
		try {
			secretsStatus = await client.call<SecretsStatus>('backup.secrets_status');
		} catch { /* leave null */ }
		if (!pageActive) return;

		// Re-attach pollers for any backup jobs the engine is still
		// running. Without this, reloading the Backups page mid-init
		// or mid-backup loses the in-page activeJobs state and the
		// progress badge disappears — the operator sees stale-looking
		// "Not initialized" / button-enabled state until the job
		// finishes and refresh() pulls the new repo_initialized /
		// last_run from the engine.
		try {
			const activeOnEngine = await client.call<BackupJob[]>('backup.jobs.list');
			if (!pageActive) return;
			for (const job of activeOnEngine) {
				if (job.state === 'pending' || job.state === 'running') {
					rehydrateJobPolling(job);
				}
			}
		} catch { /* engine didn't expose jobs.list; ignore */ }
		if (!pageActive) return;
		backupStatePoll = setInterval(refreshBackupState, 15_000);

		// Auto-open create form with config preset from ?create=config
		if (page.url.searchParams.get('create') === 'config' && isAdmin) {
			showCreate = true;
			newName = 'NASty System Recovery';
			newSources = recoverySources.map(source => source.path).join(', ');
			newSchedule = '0 3 * * *';
			selectedSources = new Set(recoverySources.map(source => source.path));
		}
	});

	/** Re-attach a polling timer for a job we discovered server-side
	 * on page mount (rather than created via startBackupJob in this
	 * session). Delegates to attachJobPoll — same terminal-state
	 * handling, same cleanup — always refreshing the profile list on
	 * completion since we don't know the caller's context here. */
	function rehydrateJobPolling(job: BackupJob) {
		attachJobPoll(job.profile_id, job, refresh);
	}

	onDestroy(() => {
		pageActive = false;
		backupStateRequest++;
		runLogRequest++;
		stopRunBackupPoll();
		stopAllJobPolls();
		if (backupStatePoll) clearInterval(backupStatePoll);
		if (runLogPoll) clearTimeout(runLogPoll);
	});

	let snapshotCounts: Record<string, number> = $state({});

	async function refresh() {
		const request = ++backupStateRequest;
		try {
			const [nextProfiles, nextStatus, schedules] = await Promise.all([
				client.call<BackupProfile[]>('backup.profile.list'),
				client.call<BackupStatus>('backup.status'),
				client.call<BackupScheduleEntry[]>('backup.schedule.list'),
			]);
			if (!pageActive || request !== backupStateRequest) return;
			profiles = nextProfiles;
			backupStatus = nextStatus;
			scheduleEntries = Object.fromEntries(schedules.map(entry => [entry.profile_id, entry]));
			window.dispatchEvent(new Event(RECOVERY_BACKUP_CHANGED_EVENT));
			// Fetch snapshot counts for initialized repos
			for (const p of profiles.filter(p => p.repo_initialized)) {
				client.call<BackupSnapshot[]>('backup.snapshots', { id: p.id })
					.then(snaps => {
						if (pageActive && request === backupStateRequest) snapshotCounts[p.id] = snaps.length;
					})
					.catch(() => {});
			}
		} catch { /* ignore */ }
	}

	async function createProfile() {
		if (!newName || !newSources || !newPassword) { createTried = true; return; }
		createTried = false;
		const target = newTargetType === 'local' ? { type: 'local' as const, path: newLocalPath }
			: newTargetType === 's3' ? { type: 's3' as const, endpoint: newS3Endpoint, region: newS3Region || undefined, bucket: newS3Bucket, access_key: newS3Key, secret_key: newS3Secret }
			: newTargetType === 'sftp' ? { type: 'sftp' as const, host: newSftpHost, user: newSftpUser, path: newSftpPath, port: parseInt(newSftpPort) || undefined }
			: newTargetType === 'rest' ? { type: 'rest' as const, url: newRestUrl, username: newRestUser || null, password: newRestPassword || null }
			: { type: 'b2' as const, bucket: newB2Bucket, bucket_id: newB2BucketId, account_id: newB2Id, account_key: newB2Key };

		const profile = {
			id: '',
			name: newName,
			enabled: true,
			sources: newSources.split(',').map(s => s.trim()).filter(Boolean),
			target,
			schedule: newSchedule.trim() || null,
			retention: {
				keep_last: parseInt(newKeepLast) || null,
				keep_daily: parseInt(newKeepDaily) || null,
				keep_weekly: parseInt(newKeepWeekly) || null,
				keep_monthly: parseInt(newKeepMonthly) || null,
				keep_yearly: parseInt(newKeepYearly) || null,
			},
			password: newPassword,
			snapshot_before: true,
			repo_initialized: false,
			last_run: null,
			trusted_cacert: newTrustedCacert.trim() || undefined,
		};

		const created = await withToast(
			() => client.call('backup.profile.create', profile),
			'Backup profile created'
		);
		if (created === undefined) return;
		showCreate = false;
		resetCreateForm();
		await refresh();
	}

	async function deleteProfile(id: string) {
		if (!await confirm('Delete backup profile?', 'The backup repository and its data will NOT be deleted.')) return;
		await withToast(() => client.call('backup.profile.delete', { id }), 'Profile deleted');
		await refresh();
	}

	async function initRepo(id: string) {
		await startBackupJob(id, 'backup.repo.init', 'Initializing repository…', refresh);
	}

	async function runBackup(id: string) {
		await startBackupJob(id, 'backup.run', 'Backup started', refresh);
	}

	async function checkRepo(id: string) {
		await startBackupJob(id, 'backup.repo.check', 'Repository check started');
	}

	async function loadSnapshots(id: string) {
		viewSnapshotsId = id;
		snapshotsLoading = true;
		try {
			snapshots = await client.call<BackupSnapshot[]>('backup.snapshots', { id });
		} catch { snapshots = []; }
		snapshotsLoading = false;
	}

	function describeSchedule(cron: string): string {
		const parts = cron.trim().split(/\s+/);
		if (parts.length !== 5) return `Cron: ${cron} (UTC)`;
		const [min, hour, dom, mon, dow] = parts;
		const scalar = (value: string) => /^\d+$/.test(value);
		const time = `${hour.padStart(2, '0')}:${min.padStart(2, '0')}`;
		const days = ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'];
		if (dom === '*' && mon === '*' && dow === '*' && scalar(min)) {
			if (hour === '*') return `Every hour at :${min.padStart(2, '0')} UTC`;
			if (!scalar(hour)) return `Cron: ${cron} (UTC)`;
			return `Daily at ${time} UTC`;
		}
		if (dom === '*' && mon === '*' && scalar(dow) && scalar(hour) && scalar(min)) {
			const d = parseInt(dow);
			return `Weekly on ${days[d === 7 ? 0 : d] ?? dow} at ${time} UTC`;
		}
		if (scalar(dom) && mon === '*' && dow === '*' && scalar(hour) && scalar(min)) {
			return `Monthly on day ${dom} at ${time} UTC`;
		}
		return `Cron: ${cron} (UTC)`;
	}

	function formatScheduleTimestamp(timestamp: string): string {
		const date = new Date(timestamp);
		if (Number.isNaN(date.getTime())) return timestamp;
		return new Intl.DateTimeFormat(undefined, {
			year: 'numeric',
			month: '2-digit',
			day: '2-digit',
			hour: '2-digit',
			minute: '2-digit',
			timeZone: 'UTC',
			timeZoneName: 'short',
		}).format(date);
	}

	function targetSummary(t: BackupProfile['target']): string {
		if (t.type === 'local') return t.path;
		if (t.type === 's3') return `s3://${t.bucket}`;
		if (t.type === 'sftp') return `${t.user}@${t.host}:${t.path}`;
		if (t.type === 'rest') return t.url;
		if (t.type === 'b2') return `b2:${t.bucket}`;
		return '?';
	}

	function backupFailureSummary(message: string): string {
		const lines = message.split('\n');
		for (const marker of ['Caused by:', 'Message:']) {
			for (let index = lines.length - 1; index >= 0; index--) {
				if (lines[index].trim() !== marker) continue;
				const detail = lines.slice(index + 1).find(line => line.trim());
				if (detail) return detail.trim();
			}
		}
		return lines.find(line => line.trim())?.trim() ?? message;
	}

	function formatRunTimestamp(timestamp: string): string {
		const date = new Date(timestamp);
		if (Number.isNaN(date.getTime())) return timestamp;
		return new Intl.DateTimeFormat(undefined, {
			year: 'numeric',
			month: '2-digit',
			day: '2-digit',
			hour: '2-digit',
			minute: '2-digit',
			second: '2-digit',
			timeZoneName: 'short',
		}).format(date);
	}

	function closeRunLogs() {
		runLogRequest++;
		viewRunLogProfile = null;
		runLogOutput = '';
		runLogLoading = false;
		if (runLogPoll) {
			clearTimeout(runLogPoll);
			runLogPoll = null;
		}
	}

	async function loadRunLogs() {
		if (!viewRunLogProfile || runLogLoading) return;
		if (runLogPoll) {
			clearTimeout(runLogPoll);
			runLogPoll = null;
		}
		const current = profiles.find(profile => profile.id === viewRunLogProfile?.id) ?? viewRunLogProfile;
		if (!isAdmin) {
			viewRunLogProfile = current;
			runLogOutput = current.last_run
				? `Latest recorded result (${formatRunTimestamp(current.last_run.timestamp)}):\n${current.last_run.message}`
				: 'No completed run has been recorded yet.';
			return;
		}
		const wasRunning = activeJobs[current.id]?.kind === 'run_backup'
			&& (activeJobs[current.id].state === 'pending' || activeJobs[current.id].state === 'running');
		const request = ++runLogRequest;
		viewRunLogProfile = current;
		runLogLoading = true;
		try {
			const grep = current.id.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
			const journal = await client.call<string>('system.logs', {
				unit: 'nasty-engine',
				lines: 500,
				grep: `(${grep}.*kind run|Starting backup.*${grep}|Backup completed.*${grep}|Backup failed.*${grep}|Auto-prune failed.*${grep})`,
			});
			if (request !== runLogRequest || viewRunLogProfile?.id !== current.id) return;
			const latest = profiles.find(profile => profile.id === current.id) ?? current;
			viewRunLogProfile = latest;
			const recorded = latest.last_run
				? `Latest recorded result (${formatRunTimestamp(latest.last_run.timestamp)}):\n${latest.last_run.message}`
				: 'No completed run has been recorded yet.';
			runLogOutput = journal.trim()
				? `${journal.trimEnd()}\n\n${recorded}`
				: `No matching journal entries are available.\n\n${recorded}`;
		} catch {
			if (request !== runLogRequest || viewRunLogProfile?.id !== current.id) return;
			const latest = profiles.find(profile => profile.id === current.id) ?? current;
			viewRunLogProfile = latest;
			const recorded = latest.last_run
				? `Latest recorded result (${formatRunTimestamp(latest.last_run.timestamp)}):\n${latest.last_run.message}`
				: 'No completed run has been recorded yet.';
			runLogOutput = `Unable to load the engine journal.\n\n${recorded}`;
		} finally {
			if (request === runLogRequest) {
				runLogLoading = false;
				const active = activeJobs[current.id];
				const stillRunning = active?.kind === 'run_backup'
					&& (active.state === 'pending' || active.state === 'running');
				if (viewRunLogProfile?.id === current.id && (wasRunning || stillRunning)) {
					runLogPoll = setTimeout(loadRunLogs, 3_000);
				}
			}
		}
	}

	function openRunLogs(profile: BackupProfile) {
		if (runLogPoll) clearTimeout(runLogPoll);
		viewRunLogProfile = profile;
		runLogOutput = '';
		void loadRunLogs();
	}

	function profileHasSystemSources(profile: BackupProfile): boolean {
		return profile.sources.some(source => {
			const components = source.split('/').filter(component => component && component !== '.');
			return !source.startsWith('/')
				|| components.length < 2
				|| components[0] !== 'fs'
				|| components.slice(1).some(component => component === '.' || component === '..');
		});
	}

	function hasRecoverySource(rawSources: string): boolean {
		const sources = new Set(rawSources.split(',').map(source => source.trim()).filter(Boolean));
		return recoverySources.some(source => sources.has(source.path));
	}
</script>

<div class="space-y-4">
	<div>
		<p class="text-sm text-muted-foreground mt-0.5">Deduplicating, encrypted backups with retention policies.</p>
	</div>

	<div class="mb-4 flex items-center gap-3">
		{#if canOperateBackups}
		<Button size="sm" onclick={() => { showCreate = !showCreate; if (showCreate) loadSourceData(); }}>
			{showCreate ? 'Cancel' : 'Create Backup'}
		</Button>
		{/if}
		{#if secretsStatus}
			{#if secretsStatus.status === 'available' && secretsStatus.backend === 'tpm-and-host'}
				<Badge variant="default" class="text-[0.65rem]"
					title="Backup passwords + cloud secrets are encrypted at rest with systemd-creds, sealed against both the TPM and the host secret. A stolen disk without TPM access reveals nothing.">
					Secrets: TPM-protected
				</Badge>
			{:else if secretsStatus.status === 'available' && secretsStatus.backend === 'host-only'}
				<Badge variant="secondary" class="text-[0.65rem]"
					title="Backup passwords + cloud secrets are encrypted at rest with systemd-creds, sealed against the host secret only (no TPM enrolled). Defense against leaked state files / support tarballs; offers no protection against a root-capable attacker.">
					Secrets: encrypted at rest
				</Badge>
			{:else if secretsStatus.status === 'unavailable'}
				<Badge variant="destructive" class="text-[0.65rem]"
					title={`systemd-creds is not usable on this host: ${secretsStatus.reason}. New backup profiles will fall back to storing secrets in plaintext until this is fixed.`}>
					Secrets: plaintext (encryption unavailable)
				</Badge>
			{/if}
		{/if}
	</div>


	{#if backupStatus?.running}
		<div class="flex items-center gap-2 rounded-md border border-blue-500/30 bg-blue-500/10 px-4 py-2 text-sm text-blue-400">
			<div class="h-3 w-3 animate-spin rounded-full border-2 border-blue-400 border-t-transparent"></div>
			Backup in progress...
		</div>
	{/if}

	{#if showCreate}
		<Card>
			<CardContent class="pt-6 space-y-4">
				<h3 class="text-lg font-semibold">New Backup Profile</h3>

				<div>
					<Label for="bk-name">Name {#if !newName && createTried}<span class="text-xs font-normal text-amber-500">required</span>{/if}</Label>
					<Input id="bk-name" bind:value={newName} placeholder="Daily offsite" class="mt-1 max-w-sm {requiredFieldCls(!newName, createTried)}" />
				</div>

				<div>
					<Label>Sources {#if !newSources && createTried}<span class="text-xs font-normal text-amber-500">required</span>{/if}</Label>
					<div class="mt-1 space-y-1">
						{#if isAdmin}
							<!-- Recovery-sensitive host state is Admin-only. The backend
							     enforces the same boundary for direct RPC callers. -->
							{#each recoverySources as source}
								<label class="flex items-center gap-2 text-sm cursor-pointer rounded px-2 py-1 hover:bg-muted/30 {selectedSources.has(source.path) ? 'bg-muted/20' : ''}">
									<input type="checkbox" checked={selectedSources.has(source.path)} onchange={() => toggleSource(source.path)} class="rounded border-input" />
									<span class="font-mono text-xs">{source.path}</span>
									<span class="text-xs text-muted-foreground">{source.label}</span>
								</label>
							{/each}
						{/if}
						<!-- Whole-filesystem sources. Useful when the user wants
						     everything under a pool without picking subvolumes
						     individually. -->
						{#each filesystems.filter(f => f.mounted) as fs}
							{const path = $derived(`/fs/${fs.name}`)}
							<label class="flex items-center gap-2 text-sm cursor-pointer rounded px-2 py-1 hover:bg-muted/30 {selectedSources.has(path) ? 'bg-muted/20' : ''}">
								<input type="checkbox" checked={selectedSources.has(path)} onchange={() => toggleSource(path)} class="rounded border-input" />
								<span class="font-mono text-xs">{path}</span>
								<span class="text-xs text-muted-foreground">whole filesystem</span>
							</label>
						{/each}
						<!-- Subvolumes -->
						{#each subvolumes as sv}
							{const path = $derived(`/fs/${sv.filesystem}/${sv.name}`)}
							<label class="flex items-center gap-2 text-sm cursor-pointer rounded px-2 py-1 hover:bg-muted/30 {selectedSources.has(path) ? 'bg-muted/20' : ''}">
								<input type="checkbox" checked={selectedSources.has(path)} onchange={() => toggleSource(path)} class="rounded border-input" />
								<span class="font-mono text-xs">{path}</span>
							</label>
						{/each}
					</div>
					<div class="mt-2 flex gap-2">
						<Input bind:value={newSources} placeholder={isAdmin ? 'Additional paths (comma-separated)' : 'Additional /fs paths (comma-separated)'} class="font-mono text-xs" />
						<Button variant="outline" size="sm" onclick={() => { createPickerOpen = true; }} title="Browse for a folder under /fs">
							<FolderOpen size={14} class="mr-1" /> Browse
						</Button>
					</div>
					{#if hasRecoverySource(newSources)}
						<div class="mt-2 rounded-md border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-xs text-amber-300">
							This recovery snapshot contains appliance authentication state, filesystem recovery keys, TLS private keys, the host credential key, and possibly Secure Boot signing keys. Anyone with the repository password can recover this material. Use a strong, separately stored password. TPM-sealed credentials can still require the original TPM. Samba/AD databases are not included because they require a transaction-safe domain backup.
						</div>
					{/if}
				</div>

				<div>
					<Label>Target</Label>
					<div class="mt-1 flex w-fit rounded-md border border-border text-xs">
						{#each ['local', 's3', 'sftp', 'rest', 'b2'] as t}
							<button onclick={() => newTargetType = t as typeof newTargetType}
								class="px-3 py-1.5 font-medium transition-colors first:rounded-l-md last:rounded-r-md {newTargetType === t ? 'bg-primary text-primary-foreground' : 'text-muted-foreground hover:bg-accent'}"
							>{t.toUpperCase()}</button>
						{/each}
					</div>
				</div>

				{#if newTargetType === 'local'}
					<div>
						<Label for="bk-local-path">Path</Label>
						<div class="mt-1 flex gap-2">
							<Input id="bk-local-path" bind:value={newLocalPath} placeholder="/fs/first/backups" class="font-mono" />
							{#if newLocalPath && newLocalPath.match(/^\/fs\/\w+\//)}
								{const parts = $derived(newLocalPath.match(/^\/fs\/(\w+)\/(.+)/))}
								{#if parts}
									<Button size="sm" variant="secondary" onclick={async () => {
										await withToast(
											() => client.call('subvolume.create', { filesystem: parts[1], name: parts[2] }),
											`Subvolume "${parts[2]}" created on ${parts[1]}`
										);
									}}>Create subvolume</Button>
								{/if}
							{/if}
						</div>
						{#if filesystems.length > 0 && !newLocalPath}
							<div class="mt-2 flex flex-wrap gap-2">
								{#each filesystems.filter(f => f.mounted) as fs}
									<Button size="xs" variant="secondary" onclick={() => newLocalPath = `/fs/${fs.name}/backups`}>
										/fs/{fs.name}/backups
									</Button>
								{/each}
							</div>
						{/if}
					</div>
				{:else if newTargetType === 's3'}
					<div class="grid grid-cols-2 gap-3">
						<div><Label for="bk-s3-ep">Endpoint</Label><Input id="bk-s3-ep" bind:value={newS3Endpoint} placeholder="s3.amazonaws.com" class="mt-1 font-mono" /></div>
						<div><Label for="bk-s3-rg">Region</Label><Input id="bk-s3-rg" bind:value={newS3Region} placeholder="us-east-1" class="mt-1 font-mono" /></div>
						<div><Label for="bk-s3-bk">Bucket</Label><Input id="bk-s3-bk" bind:value={newS3Bucket} placeholder="my-backups" class="mt-1 font-mono" /></div>
						<div><Label for="bk-s3-key">Access Key</Label><Input id="bk-s3-key" bind:value={newS3Key} class="mt-1 font-mono" /></div>
						<div><Label for="bk-s3-sec">Secret Key</Label><Input id="bk-s3-sec" type="password" bind:value={newS3Secret} class="mt-1 font-mono" /></div>
					</div>
				{:else if newTargetType === 'sftp'}
					<div class="grid grid-cols-4 gap-3">
						<div><Label for="bk-sftp-h">Host</Label><Input id="bk-sftp-h" bind:value={newSftpHost} placeholder="backup.example.com" class="mt-1 font-mono" /></div>
						<div><Label for="bk-sftp-port">Port</Label><Input id="bk-sftp-port" type="number" bind:value={newSftpPort} placeholder="22" class="mt-1 font-mono" /></div>
						<div><Label for="bk-sftp-u">User</Label><Input id="bk-sftp-u" bind:value={newSftpUser} placeholder="backup" class="mt-1 font-mono" /></div>
						<div><Label for="bk-sftp-p">Path</Label><Input id="bk-sftp-p" bind:value={newSftpPath} placeholder="/backups/nasty" class="mt-1 font-mono" /></div>
					</div>
				{:else if newTargetType === 'rest'}
					<div>
						<Label for="bk-rest">REST URL</Label>
						<Input id="bk-rest" bind:value={newRestUrl} placeholder="https://rest-server:8000/nasty" class="mt-1 font-mono" />
						<p class="mt-1 text-xs text-muted-foreground">Don't include user:password@ in the URL — use the fields below.</p>
					</div>
					<div class="grid grid-cols-2 gap-3">
						<div><Label for="bk-rest-user">Username</Label><Input id="bk-rest-user" bind:value={newRestUser} placeholder="nasty-backup" class="mt-1 font-mono" /></div>
						<div><Label for="bk-rest-pass">Password</Label><Input id="bk-rest-pass" type="password" bind:value={newRestPassword} class="mt-1 font-mono" /></div>
					</div>
				{:else if newTargetType === 'b2'}
					<div class="grid grid-cols-2 gap-3">
						<div><Label for="bk-b2-bk">Bucket Name</Label><Input id="bk-b2-bk" bind:value={newB2Bucket} class="mt-1 font-mono" /></div>
						<div><Label for="bk-b2-bkid">Bucket ID</Label><Input id="bk-b2-bkid" bind:value={newB2BucketId} class="mt-1 font-mono" /></div>
						<div><Label for="bk-b2-id">Application Key ID</Label><Input id="bk-b2-id" bind:value={newB2Id} class="mt-1 font-mono" /></div>
						<div><Label for="bk-b2-key">Application Key</Label><Input id="bk-b2-key" type="password" bind:value={newB2Key} class="mt-1 font-mono" /></div>
					</div>
					<p class="text-xs text-muted-foreground">Find the bucket name and bucket ID on Backblaze's Buckets page. Use the key ID and application key from Application Keys.</p>
				{/if}

				{#if newTargetType === 'rest' || newTargetType === 's3' || newTargetType === 'b2'}
					<div>
						<Label for="bk-cacert">Trusted CA Certificate <span class="text-xs font-normal text-muted-foreground">(optional)</span></Label>
						<textarea id="bk-cacert" bind:value={newTrustedCacert}
							placeholder={'-----BEGIN CERTIFICATE-----\nMIID…\n-----END CERTIFICATE-----'}
							rows="5"
							class="mt-1 w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-xs"></textarea>
						<p class="mt-1 text-xs text-muted-foreground">Paste a PEM-encoded CA certificate to trust this destination's self-signed (or private-CA) TLS chain. Leave empty when the destination uses a publicly-trusted certificate.</p>
					</div>
				{/if}

				<div>
					<Label for="bk-pass">Encryption Password {#if !newPassword && createTried}<span class="text-xs font-normal text-amber-500">required</span>{/if}</Label>
					<Input id="bk-pass" type="password" bind:value={newPassword} placeholder="strong-password" class="mt-1 {requiredFieldCls(!newPassword, createTried)}" />
					<p class="mt-1 text-xs text-muted-foreground">Used to encrypt the backup repository. Store this safely — losing it means losing access to backups.</p>
				</div>

				<div>
					<Label>Schedule</Label>
					<div class="mt-1 flex w-fit rounded-md border border-border text-xs">
						{#each [['hourly', 'Hourly'], ['daily', 'Daily (03:00 UTC)'], ['weekly', 'Weekly (Sun 02:00 UTC)'], ['custom', 'Custom']] as [val, label]}
							<button onclick={() => applySchedulePreset(val as typeof schedulePreset)}
								class="px-3 py-1.5 font-medium transition-colors first:rounded-l-md last:rounded-r-md {schedulePreset === val ? 'bg-primary text-primary-foreground' : 'text-muted-foreground hover:bg-accent'}"
							>{label}</button>
						{/each}
					</div>
					{#if schedulePreset === 'custom'}
						<Input bind:value={newSchedule} placeholder="Leave empty for manual only" class="mt-2 max-w-md font-mono" />
						<p class="mt-1 text-xs text-muted-foreground">Cron format: minute hour day month weekday, evaluated in UTC. Empty = manual only (use "Run Now").</p>
					{:else if newSchedule}
						<p class="mt-2 text-xs text-muted-foreground font-mono">{newSchedule}</p>
					{/if}
				</div>

				<div>
					<Label>Retention</Label>
					<div class="mt-1 grid grid-cols-5 gap-3">
						<div><label for="bk-kl" class="text-xs text-muted-foreground">Keep Last</label><Input id="bk-kl" type="number" bind:value={newKeepLast} class="mt-1" /></div>
						<div><label for="bk-kd" class="text-xs text-muted-foreground">Keep Daily</label><Input id="bk-kd" type="number" bind:value={newKeepDaily} class="mt-1" /></div>
						<div><label for="bk-kw" class="text-xs text-muted-foreground">Keep Weekly</label><Input id="bk-kw" type="number" bind:value={newKeepWeekly} class="mt-1" /></div>
						<div><label for="bk-km" class="text-xs text-muted-foreground">Keep Monthly</label><Input id="bk-km" type="number" bind:value={newKeepMonthly} class="mt-1" /></div>
						<div><label for="bk-ky" class="text-xs text-muted-foreground">Keep Yearly</label><Input id="bk-ky" type="number" bind:value={newKeepYearly} class="mt-1" /></div>
					</div>
				</div>

				<!-- Stays enabled so clicking Create triggers the amber decoration
				     on whichever required field is missing. The handler validates
				     before calling the server. -->
				<Button onclick={createProfile}>Create</Button>
			</CardContent>
		</Card>
	{/if}

	{#if loading}
		<p class="text-muted-foreground">Loading...</p>
	{:else if profiles.length === 0 && !showCreate}
		<div class="flex flex-col items-center justify-center py-12 text-center">
			<p class="text-muted-foreground">No backup profiles configured.</p>
			<p class="mt-1 text-sm text-muted-foreground">Create a backup profile to start protecting your data.</p>
		</div>
	{:else}
		<div class="space-y-3">
			{#each profiles as profile}
				{const canManageProfile = $derived(canOperateBackups && (isAdmin || !profileHasSystemSources(profile)))}
				{const profileSchedule = $derived(profile.schedule?.trim())}
				<Card>
					<CardContent class="pt-4 pb-4">
						<div class="flex items-start justify-between">
							<div>
								<div class="flex items-center gap-2">
									<span class="font-semibold">{profile.name}</span>
									<Badge variant={profile.repo_initialized ? 'default' : 'secondary'} class="text-[0.6rem]">
										{profile.repo_initialized ? 'Ready' : 'Not initialized'}
									</Badge>
									{#if activeJobs[profile.id]}
										{const job = $derived(activeJobs[profile.id])}
										<Badge variant="outline" class="text-[0.6rem] animate-pulse">
											{job.kind === 'init_repo' ? 'Initializing…' : job.kind === 'run_backup' ? 'Backing up…' : job.kind === 'restore' ? 'Restoring…' : 'Checking…'}
										</Badge>
										{#if job.kind === 'restore' && job.progress_fraction != null}
											<div class="bg-muted h-1.5 w-24 overflow-hidden rounded">
												<div class="bg-primary h-full" style="width: {Math.round((job.progress_fraction ?? 0) * 100)}%"></div>
											</div>
										{/if}
									{/if}
									{#if profileSchedule}
										{const scheduleEntry = $derived(scheduleEntries[profile.id])}
										<Badge variant="outline" class="text-[0.6rem]">{describeSchedule(profileSchedule)}</Badge>
										{#if scheduleEntry?.next_run_at}
											<span class="text-[0.6rem] text-muted-foreground">Next: {formatScheduleTimestamp(scheduleEntry.next_run_at)}</span>
										{:else if scheduleEntry?.schedule_error}
											<span class="text-[0.6rem] text-destructive">Invalid schedule</span>
										{/if}
									{:else}
										<Badge variant="secondary" class="text-[0.6rem]">Manual</Badge>
									{/if}
								</div>
								<div class="mt-1 text-xs text-muted-foreground font-mono">{targetSummary(profile.target)}</div>
								<div class="mt-0.5 text-xs text-muted-foreground">{profile.sources.join(', ')}</div>
								<div class="mt-2 flex flex-wrap gap-x-4 gap-y-1 text-xs text-muted-foreground">
									{#if snapshotCounts[profile.id] != null}
										<span>{snapshotCounts[profile.id]} snapshot{snapshotCounts[profile.id] !== 1 ? 's' : ''}</span>
									{/if}
									{#if profile.last_run?.bytes_added != null}
										<span>Last added: {formatBytes(profile.last_run.bytes_added)}</span>
									{/if}
									{#if profile.last_run?.files_new != null || profile.last_run?.files_changed != null}
										<span>{profile.last_run.files_new ?? 0} new, {profile.last_run.files_changed ?? 0} changed</span>
									{/if}
								</div>
								{#if profile.last_run}
									<div class="mt-1 text-xs {profile.last_run.success ? 'text-green-400' : 'text-red-400'}">
										Last: {profile.last_run.success ? 'Success' : 'Failed'} — {formatRunTimestamp(profile.last_run.timestamp)} ({profile.last_run.duration_secs}s)
									</div>
									{#if !profile.last_run.success}
										<div class="mt-1 max-w-3xl break-words text-xs text-red-300">{backupFailureSummary(profile.last_run.message)}</div>
									{/if}
								{/if}
							</div>
							<div class="flex flex-wrap justify-end gap-2">
								{#if profile.last_run || activeJobs[profile.id]?.kind === 'run_backup'}
									<Button size="xs" variant="outline" onclick={() => openRunLogs(profile)}>Logs</Button>
								{/if}
								{#if canManageProfile}
								{#if !profile.repo_initialized}
									<Button size="xs" onclick={() => initRepo(profile.id)} disabled={activeJobs[profile.id] !== undefined}>
										{activeJobs[profile.id] ? 'Init Repo…' : 'Init Repo'}
									</Button>
								{:else}
									<Button size="xs" variant="secondary" onclick={() => runBackup(profile.id)}
										disabled={activeJobs[profile.id] !== undefined}>
										{activeJobs[profile.id]?.kind === 'run_backup' ? 'Running…' : 'Run Now'}
									</Button>
									<Button size="xs" variant="secondary" onclick={() => loadSnapshots(profile.id)}>Snapshots</Button>
									<Button size="xs" variant="secondary" onclick={() => checkRepo(profile.id)} disabled={activeJobs[profile.id] !== undefined}>
										{activeJobs[profile.id]?.kind === 'check_repo' ? 'Checking…' : 'Check'}
									</Button>
								{/if}
				<Button size="xs" variant="secondary" onclick={() => startEdit(profile)} disabled={activeJobs[profile.id] !== undefined}>Edit</Button>
				<Button size="xs" variant="destructive" onclick={() => deleteProfile(profile.id)} disabled={activeJobs[profile.id] !== undefined}>Delete</Button>
								{:else if profileHasSystemSources(profile)}
									<Badge variant="secondary" class="text-[0.6rem]">Admin required</Badge>
								{/if}
							</div>
						</div>
						{#if editId === profile.id}
							<div class="mt-4 border-t border-border pt-4 space-y-3">
								<div class="grid grid-cols-2 gap-3">
									<div>
										<Label>Name</Label>
										<Input bind:value={editName} class="mt-1" />
									</div>
									<div>
										<Label>Sources (comma-separated)</Label>
										<div class="mt-1 flex gap-2">
											<Input bind:value={editSources} class="font-mono" />
											<Button variant="outline" size="sm" onclick={() => { editPickerOpen = true; }} title="Browse for a folder under /fs">
												<FolderOpen size={14} />
											</Button>
										</div>
									</div>
								</div>

								<div>
									<Label>Target</Label>
									<div class="mt-1 flex w-fit rounded-md border border-border text-xs">
										{#each ['local', 's3', 'sftp', 'rest', 'b2'] as t}
											<button onclick={() => editTargetType = t as typeof editTargetType}
												class="px-3 py-1.5 font-medium transition-colors first:rounded-l-md last:rounded-r-md {editTargetType === t ? 'bg-primary text-primary-foreground' : 'text-muted-foreground hover:bg-accent'}"
											>{t.toUpperCase()}</button>
										{/each}
									</div>
									{#if profile.repo_initialized}
										<p class="mt-1 text-xs text-muted-foreground">Repository is already initialized at the current target. Changing the destination here will require a fresh Init Repo on the new target.</p>
									{/if}
								</div>

								{#if editTargetType === 'local'}
									<div>
										<Label for="ed-local-path">Path</Label>
										<Input id="ed-local-path" bind:value={editLocalPath} placeholder="/fs/first/backups" class="mt-1 font-mono" />
									</div>
								{:else if editTargetType === 's3'}
									<div class="grid grid-cols-2 gap-3">
										<div><Label for="ed-s3-ep">Endpoint</Label><Input id="ed-s3-ep" bind:value={editS3Endpoint} placeholder="s3.amazonaws.com" class="mt-1 font-mono" /></div>
										<div><Label for="ed-s3-rg">Region</Label><Input id="ed-s3-rg" bind:value={editS3Region} placeholder="us-east-1" class="mt-1 font-mono" /></div>
										<div><Label for="ed-s3-bk">Bucket</Label><Input id="ed-s3-bk" bind:value={editS3Bucket} placeholder="my-backups" class="mt-1 font-mono" /></div>
										<div><Label for="ed-s3-key">Access Key</Label><Input id="ed-s3-key" bind:value={editS3Key} class="mt-1 font-mono" /></div>
										<div class="col-span-2">
											<Label for="ed-s3-sec">Secret Key</Label>
											<Input id="ed-s3-sec" type="password" bind:value={editS3Secret} placeholder="Leave blank to keep existing" class="mt-1 font-mono" />
										</div>
									</div>
								{:else if editTargetType === 'sftp'}
									<div class="grid grid-cols-4 gap-3">
										<div><Label for="ed-sftp-h">Host</Label><Input id="ed-sftp-h" bind:value={editSftpHost} placeholder="backup.example.com" class="mt-1 font-mono" /></div>
										<div><Label for="ed-sftp-port">Port</Label><Input id="ed-sftp-port" type="number" bind:value={editSftpPort} placeholder="22" class="mt-1 font-mono" /></div>
										<div><Label for="ed-sftp-u">User</Label><Input id="ed-sftp-u" bind:value={editSftpUser} placeholder="backup" class="mt-1 font-mono" /></div>
										<div><Label for="ed-sftp-p">Path</Label><Input id="ed-sftp-p" bind:value={editSftpPath} placeholder="/backups/nasty" class="mt-1 font-mono" /></div>
									</div>
								{:else if editTargetType === 'rest'}
									<div>
										<Label for="ed-rest">REST URL</Label>
										<Input id="ed-rest" bind:value={editRestUrl} placeholder="https://rest-server:8000/nasty" class="mt-1 font-mono" />
									</div>
									<div class="grid grid-cols-2 gap-3">
										<div><Label for="ed-rest-user">Username</Label><Input id="ed-rest-user" bind:value={editRestUser} placeholder="nasty-backup" class="mt-1 font-mono" /></div>
										<div>
											<Label for="ed-rest-pass">Password</Label>
											<Input id="ed-rest-pass" type="password" bind:value={editRestPassword} placeholder="Leave blank to keep existing" class="mt-1 font-mono" />
										</div>
									</div>
								{:else if editTargetType === 'b2'}
									<div class="grid grid-cols-2 gap-3">
										<div><Label for="ed-b2-bk">Bucket Name</Label><Input id="ed-b2-bk" bind:value={editB2Bucket} class="mt-1 font-mono" /></div>
										<div><Label for="ed-b2-bkid">Bucket ID</Label><Input id="ed-b2-bkid" bind:value={editB2BucketId} class="mt-1 font-mono" /></div>
										<div><Label for="ed-b2-id">Application Key ID</Label><Input id="ed-b2-id" bind:value={editB2Id} class="mt-1 font-mono" /></div>
										<div>
											<Label for="ed-b2-key">Application Key</Label>
											<Input id="ed-b2-key" type="password" bind:value={editB2Key} placeholder="Leave blank to keep existing" class="mt-1 font-mono" />
										</div>
									</div>
									<p class="mt-1 text-xs text-muted-foreground">Older B2 profiles need a bucket ID. If you entered your account ID, replace it with the application key ID. Leave the application key blank to keep the saved key.</p>
								{/if}

								{#if editTargetType === 'rest' || editTargetType === 's3' || editTargetType === 'b2'}
									<div>
										<Label for="ed-cacert">Trusted CA Certificate <span class="text-xs font-normal text-muted-foreground">(optional)</span></Label>
										<textarea id="ed-cacert" bind:value={editTrustedCacert}
											placeholder={'-----BEGIN CERTIFICATE-----\nMIID…\n-----END CERTIFICATE-----'}
											rows="5"
											class="mt-1 w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-xs"></textarea>
										<p class="mt-1 text-xs text-muted-foreground">PEM-encoded CA certificate to trust for this destination's TLS chain. Empty = use system roots only.</p>
									</div>
								{/if}

								<div>
									<Label>Schedule</Label>
									<div class="mt-1 flex w-fit rounded-md border border-border text-xs">
									{#each [['hourly', 'Hourly'], ['daily', 'Daily (03:00 UTC)'], ['weekly', 'Weekly (Sun 02:00 UTC)'], ['custom', 'Custom']] as [val, label]}
											<button onclick={() => applyEditSchedulePreset(val as SchedulePreset)}
												class="px-3 py-1.5 font-medium transition-colors first:rounded-l-md last:rounded-r-md {editSchedulePreset === val ? 'bg-primary text-primary-foreground' : 'text-muted-foreground hover:bg-accent'}"
											>{label}</button>
										{/each}
									</div>
									{#if editSchedulePreset === 'custom'}
										<Input bind:value={editSchedule} placeholder="Leave empty for manual only" class="mt-2 max-w-md font-mono" />
										<p class="mt-1 text-xs text-muted-foreground">Cron format: minute hour day month weekday, evaluated in UTC. Empty = manual only (use "Run Now").</p>
									{:else if editSchedule}
										<p class="mt-2 text-xs text-muted-foreground font-mono">{editSchedule}</p>
									{/if}
								</div>
								<div>
									<Label>Encryption Password</Label>
									<Input type="password" bind:value={editPassword} placeholder="Leave blank to keep existing" class="mt-1 max-w-md" />
								</div>
								<div>
									<Label>Retention</Label>
									<div class="mt-1 grid grid-cols-5 gap-3">
										<div><label for="ed-kl" class="text-xs text-muted-foreground">Keep Last</label><Input id="ed-kl" type="number" bind:value={editKeepLast} class="mt-1" /></div>
										<div><label for="ed-kd" class="text-xs text-muted-foreground">Keep Daily</label><Input id="ed-kd" type="number" bind:value={editKeepDaily} class="mt-1" /></div>
										<div><label for="ed-kw" class="text-xs text-muted-foreground">Keep Weekly</label><Input id="ed-kw" type="number" bind:value={editKeepWeekly} class="mt-1" /></div>
										<div><label for="ed-km" class="text-xs text-muted-foreground">Keep Monthly</label><Input id="ed-km" type="number" bind:value={editKeepMonthly} class="mt-1" /></div>
										<div><label for="ed-ky" class="text-xs text-muted-foreground">Keep Yearly</label><Input id="ed-ky" type="number" bind:value={editKeepYearly} class="mt-1" /></div>
									</div>
								</div>
								<div class="flex gap-2">
									<Button size="sm" onclick={saveEdit} disabled={activeJobs[profile.id] !== undefined}>Save</Button>
									<Button size="sm" variant="secondary" onclick={() => editId = null}>Cancel</Button>
								</div>
							</div>
						{/if}
					</CardContent>
				</Card>
			{/each}
		</div>
	{/if}
</div>

<!-- Backup profile history modal -->
<Dialog.Root open={viewRunLogProfile !== null} onOpenChange={(open) => { if (!open) closeRunLogs(); }}>
	<Dialog.Content class="flex max-h-[75vh] w-[92vw] max-w-4xl flex-col gap-0 bg-card p-0">
		<Dialog.Header class="border-b border-border px-4 py-3 pr-12">
			<Dialog.Title class="text-sm">Backup profile history</Dialog.Title>
			<Dialog.Description class="text-xs">
				{#if viewRunLogProfile && activeJobs[viewRunLogProfile.id]?.kind === 'run_backup'}
					{viewRunLogProfile.name} — backup currently in progress
				{:else if viewRunLogProfile?.last_run}
					{viewRunLogProfile.name} — {formatRunTimestamp(viewRunLogProfile.last_run.timestamp)} — {viewRunLogProfile.last_run.success ? 'Succeeded' : 'Failed'} in {viewRunLogProfile.last_run.duration_secs}s
				{/if}
			</Dialog.Description>
		</Dialog.Header>
		<div class="min-h-0 flex-1 overflow-auto p-4">
			<div class="mb-3 flex justify-end">
				<Button size="xs" variant="secondary" disabled={runLogLoading} onclick={loadRunLogs}>
					{runLogLoading ? 'Loading…' : 'Refresh'}
				</Button>
			</div>
			{#if runLogLoading && !runLogOutput}
				<p class="text-sm text-muted-foreground">Loading backup logs...</p>
			{:else}
				<pre class="min-h-32 whitespace-pre-wrap break-words rounded-md bg-black/40 p-4 font-mono text-xs leading-relaxed text-foreground">{runLogOutput}</pre>
			{/if}
		</div>
	</Dialog.Content>
</Dialog.Root>

<!-- Snapshots modal -->
<Dialog.Root open={viewSnapshotsId !== null} onOpenChange={(open) => { if (!open) viewSnapshotsId = null; }}>
	<Dialog.Content class="flex max-h-[70vh] w-[90vw] max-w-3xl flex-col gap-0 bg-card p-0">
		<Dialog.Header class="border-b border-border px-4 py-3 pr-12">
			<Dialog.Title class="text-sm">Snapshots</Dialog.Title>
		</Dialog.Header>
		<div class="flex-1 overflow-auto p-4">
			{#if snapshotsLoading}
				<p class="text-sm text-muted-foreground">Loading...</p>
			{:else if snapshots.length === 0}
				<p class="text-sm text-muted-foreground">No snapshots yet.</p>
			{:else}
				<table class="w-full text-sm">
					<thead>
						<tr class="border-b border-border text-xs text-muted-foreground">
							<th class="p-2 text-left">ID</th>
							<th class="p-2 text-left">Time</th>
							<th class="p-2 text-left">Host</th>
							<th class="p-2 text-left">Paths</th>
							<th class="p-2 text-left"></th>
						</tr>
					</thead>
					<tbody>
						{#each snapshots as snap}
							<tr class="border-b border-border/50">
								<td class="p-2 font-mono text-xs">{snap.id.slice(0, 8)}</td>
								<td class="p-2 text-xs">{snap.time.slice(0, 19).replace('T', ' ')}</td>
								<td class="p-2 text-xs">{snap.hostname}</td>
								<td class="p-2 text-xs text-muted-foreground">{snap.paths.join(', ')}</td>
								<td class="p-2 text-right">
									<Button
										size="xs"
										variant="secondary"
										disabled={viewSnapshotsId !== null && activeJobs[viewSnapshotsId] !== undefined}
										onclick={() => { if (viewSnapshotsId) openRestore(viewSnapshotsId, snap); }}
									>
										Restore
									</Button>
								</td>
							</tr>
						{/each}
					</tbody>
				</table>
			{/if}
		</div>
	</Dialog.Content>
</Dialog.Root>

<!-- Restore dialog -->
<Dialog.Root open={restoreSnapshot !== null} onOpenChange={(open) => { if (!open) closeRestore(); }}>
	<Dialog.Content class="max-w-[32rem]">
		<Dialog.Header>
			<Dialog.Title>Restore snapshot</Dialog.Title>
			<Dialog.Description class="text-xs">
				{#if restoreSnapshot}
					Restoring snapshot {restoreSnapshot.id.slice(0, 8)} from {restoreSnapshot.time.slice(0, 19).replace('T', ' ')}.
					Files are written into the chosen filesystem; existing files are only replaced
					when overwrite is enabled, and nothing else is deleted.
				{/if}
			</Dialog.Description>
		</Dialog.Header>

		<div>
			<Label for="restore-fs">Destination filesystem</Label>
			<select id="restore-fs" class="mt-1 w-full rounded-md border border-input bg-background px-3 py-2 text-sm" bind:value={restoreFs}>
				{#each filesystems.filter(f => f.mounted) as fs}
					<option value={fs.name}>{fs.name}</option>
				{/each}
			</select>
		</div>

		<div>
			<Label for="restore-subpath">Subfolder <span class="text-xs font-normal text-muted-foreground">(optional)</span></Label>
			<Input id="restore-subpath" bind:value={restoreSubpath} placeholder="restored/2026-07-09" class="mt-1 font-mono" />
			<p class="mt-1 text-xs text-muted-foreground font-mono">
				Destination: /fs/{restoreFs || '<fs>'}{restoreSubpath ? '/' + restoreSubpath.replace(/^\/+/, '') : ''}
			</p>
		</div>

		<label class="flex items-center gap-2 text-sm">
			<input type="checkbox" bind:checked={restoreAllowOverwrite} class="rounded border-input" />
			Overwrite existing files (allow restoring into a non-empty folder)
		</label>

		<Dialog.Footer>
			<Button variant="secondary" size="sm" onclick={closeRestore}>Cancel</Button>
			<Button size="sm" disabled={!restoreFs} onclick={startRestore}>Restore</Button>
		</Dialog.Footer>
	</Dialog.Content>
</Dialog.Root>

<!-- Path picker shared by the create form and per-profile edit form.
     Only one is ever open at a time. -->
<PathPicker
	open={createPickerOpen}
	title="Pick a backup source"
	onPick={(path) => {
		newSources = appendPath(newSources, path);
		createPickerOpen = false;
	}}
	onClose={() => { createPickerOpen = false; }}
/>
<PathPicker
	open={editPickerOpen}
	title="Pick a backup source"
	onPick={(path) => {
		editSources = appendPath(editSources, path);
		editPickerOpen = false;
	}}
	onClose={() => { editPickerOpen = false; }}
/>
