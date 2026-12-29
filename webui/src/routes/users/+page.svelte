<script lang="ts">
	import { onMount } from 'svelte';
	import { getClient } from '$lib/client';
	import { hasUnscopedMutationAccess } from '$lib/access';
	import { withToast } from '$lib/toast.svelte';
	import { confirm } from '$lib/confirm.svelte';
	import { requiredFieldCls } from '$lib/utils';
	import type {
		UserInfo,
		ApiTokenInfo,
		ApiTokenCreated,
		Filesystem,
		SmbGroup,
		OidcSettings,
		WebauthnConfigInfo,
		WebauthnCredentialSummary,
		WebauthnRegisterStart,
		UserRole,
		AuthMe,
	} from '$lib/types';
	import { Button } from '$lib/components/ui/button';
	import { Badge } from '$lib/components/ui/badge';
	import { Input } from '$lib/components/ui/input';
	import { Label } from '$lib/components/ui/label';
	import { Card, CardContent } from '$lib/components/ui/card';
	import * as Dialog from '$lib/components/ui/dialog';
	import SortTh from '$lib/components/SortTh.svelte';
	import { Trash2, Plus } from '@lucide/svelte';
	import { startRegistration } from '@simplewebauthn/browser';

	let activeTab: 'users' | 'tokens' | 'sso' = $state('users');

	let users: UserInfo[] = $state([]);

	// ── Column sorting (main users table) ───────────────────────────────
	type UserSortKey = 'username' | 'role';
	let userSortKey = $state<UserSortKey>('username');
	let userSortDir = $state<'asc' | 'desc'>('asc');
	function toggleUserSort(key: UserSortKey) {
		if (userSortKey === key) userSortDir = userSortDir === 'asc' ? 'desc' : 'asc';
		else { userSortKey = key; userSortDir = 'asc'; }
	}
	const sortedUsers = $derived.by(() => {
		const sign = userSortDir === 'asc' ? 1 : -1;
		// admin > operator > read-only when descending.
		const roleRank = (r: string) => (r === 'admin' ? 4 : r === 'operator' ? 3 : r === 'readonly' ? 2 : 1);
		return [...users].sort((a, b) => {
			let cmp =
				userSortKey === 'role'
					? roleRank(a.role) - roleRank(b.role)
					: a.username.localeCompare(b.username, undefined, { numeric: true });
			if (cmp === 0) cmp = a.username.localeCompare(b.username, undefined, { numeric: true });
			return sign * cmp;
		});
	});
	let apiTokens: ApiTokenInfo[] = $state([]);
	let filesystems: Filesystem[] = $state([]);
	let loading = $state(true);
	let showCreate = $state(false);
	let showCreateToken = $state(false);

	let newUsername = $state('');
	let newPassword = $state('');
	let newPasswordConfirm = $state('');
	let newRole = $state<UserRole>('readonly');
	let newFilePrincipal = $state('');
	const newRoleDescription = $derived(
		newRole === 'admin' ? 'Full system management access.'
		: newRole === 'operator' ? 'Can operate storage and services without full administrative access.'
		: newRole === 'readonly' ? 'Can view management information without making changes.'
		: 'Personal file portal only. Requires an existing SMB or domain user principal.'
	);
	const newFilePrincipalError = $derived.by((): string | null => {
		if (newRole !== 'user') return null;
		const principal = newFilePrincipal.trim();
		if (!principal) return 'A file principal is required.';
		if (principal.length > 256 || [...principal].some((character) => character.charCodeAt(0) < 32)) {
			return 'Principal must be 256 characters or fewer and contain no control characters.';
		}
		return null;
	});

	let newTokenName = $state('');
	let newTokenRole = $state<'admin' | 'readonly' | 'operator'>('operator');
	let newTokenFs = $state('');
	let newTokenExpiry = $state('');
	let newTokenAllowedIPs = $state('');
	let createdToken = $state<ApiTokenCreated | null>(null);
	let tokenCopied = $state(false);

	let pwUser = $state<string | null>(null);
	let pwNew = $state('');
	let pwConfirm = $state('');

	// ── WebAuthn security keys for the current user (#289 PR #1) ──
	// Lives here rather than on a separate page because security
	// keys are an authentication factor — same access-control bucket
	// as users / tokens / OIDC. List + config are loaded alongside
	// the rest of the page's data in `refresh()`. Origin-precheck
	// (IP / non-https / wrong hostname) gates the Add button so the
	// operator never types a label only to hit a cryptic browser
	// rejection from a doomed `navigator.credentials.create`.
	let webauthnCreds: WebauthnCredentialSummary[] = $state([]);
	let webauthnConfig: WebauthnConfigInfo | null = $state(null);
	let webauthnShowAdd = $state(false);
	let webauthnLabel = $state('');
	let webauthnRegistering = $state(false);
	let webauthnDeleting = $state<string | null>(null);
	let webauthnResetting = $state<string | null>(null);
	let webauthnRegisterError = $state<string | null>(null);
	const webauthnBrowserSupported = $derived(
		typeof window !== 'undefined'
			&& 'PublicKeyCredential' in window
			&& typeof navigator !== 'undefined'
			&& !!navigator.credentials?.create,
	);
	const webauthnIsLikelyIp = $derived.by((): boolean => {
		if (typeof window === 'undefined') return false;
		const h = window.location.hostname;
		return /^\d{1,3}(\.\d{1,3}){3}$/.test(h) || h.startsWith('[');
	});
	const webauthnIsSecureContext = $derived(
		typeof window !== 'undefined'
			&& (window.isSecureContext || window.location.hostname === 'localhost'),
	);
	const webauthnHostnameMatchesRp = $derived.by((): boolean => {
		if (typeof window === 'undefined' || !webauthnConfig) return true;
		const h = window.location.hostname.toLowerCase();
		const rp = webauthnConfig.rp_id.toLowerCase();
		// The engine accepts only the exact host (any port), not subdomains.
		return h === rp;
	});
	const webauthnOriginBlocker = $derived.by((): string | null => {
		if (webauthnIsLikelyIp) {
			return webauthnConfig
				? `WebAuthn cannot be used over an IP address. Visit https://${webauthnConfig.rp_id} to register security keys here.`
				: 'WebAuthn cannot be used over an IP address — visit this NASty by hostname.';
		}
		if (!webauthnIsSecureContext) {
			return webauthnConfig
				? `WebAuthn requires HTTPS. Visit https://${webauthnConfig.rp_id} to register security keys.`
				: 'WebAuthn requires HTTPS.';
		}
		if (!webauthnHostnameMatchesRp && webauthnConfig) {
			return `You're on ${window.location.hostname}, but this NASty registers security keys under ${webauthnConfig.rp_id}. Visit https://${webauthnConfig.rp_id} to register here.`;
		}
		return null;
	});
	const webauthnCanRegister = $derived(
		webauthnBrowserSupported && webauthnOriginBlocker === null,
	);

	// System users (protocol access)
	interface SystemUser { username: string; uid: number; }
	let systemUsers: SystemUser[] = $state([]);
	let canMutateSmbIdentities = $state(false);
	let showCreateSystemUser = $state(false);
	let newSysUsername = $state('');
	let newSysPassword = $state('');
	let newSysPasswordConfirm = $state('');
	let newSysSmbAccess = $state(true);
	let creatingSysUser = $state(false);
	let newSysGroups: string[] = $state([]);
	let expandedUser = $state<string | null>(null);
	let sysPwUser = $state<string | null>(null);
	let sysPwNew = $state('');
	let sysPwConfirm = $state('');

	// Groups
	let groups: SmbGroup[] = $state([]);
	let showCreateGroup = $state(false);
	let newGroupName = $state('');
	let expandedGroup = $state<string | null>(null);
	let addMemberGroup = $state<string | null>(null);
	let addMemberUser = $state('');
	// Per-form "tried" flags. Amber required-field decoration only kicks
	// in after the operator clicks the submit button at least once on
	// each form, so a freshly-opened dialog isn't lit up like an alarm.
	let createUserTried = $state(false);
	let changePwTried = $state(false);
	let sysPwTried = $state(false);
	let newGroupTried = $state(false);
	let newTokenTried = $state(false);

	// ── Single Sign-On (OIDC) ──────────────────────────────────
	let oidc: OidcSettings | null = $state(null);
	let oidcSecretSet = $state(false);
	let oidcSecretInput = $state('');
	let oidcSavingConfig = $state(false);
	let oidcTesting = $state(false);
	let oidcTestSampleClaims = $state('{\n  "groups": ["nasty-admins"]\n}');
	let oidcTestResult = $state<string | null>(null);
	const SECRET_PLACEHOLDER = '<unchanged>';

	async function loadOidc() {
		try {
			const cfg = await client.call<OidcSettings>('auth.oidc.config_status');
			oidc = cfg;
			oidcSecretSet = cfg.client_secret === '<set>';
			oidcSecretInput = '';
		} catch (e) {
			console.error('failed to load OIDC config', e);
		}
	}

	async function saveOidc() {
		if (!oidc) return;
		oidcSavingConfig = true;
		try {
			const payload: OidcSettings = {
				...oidc,
				// Send the placeholder when the operator hasn't typed a new secret —
				// engine keeps the previous value.
				client_secret: oidcSecretInput.length > 0 ? oidcSecretInput : SECRET_PLACEHOLDER,
			};
			await withToast(() => client.call('auth.oidc.update_config', payload), 'OIDC configuration saved');
			oidcSecretInput = '';
			await loadOidc();
		} finally {
			oidcSavingConfig = false;
		}
	}

	async function testOidcMapping() {
		oidcTesting = true;
		oidcTestResult = null;
		try {
			const claims = JSON.parse(oidcTestSampleClaims);
			const res = await client.call<{ role: string | null }>('auth.oidc.test', { claims });
			oidcTestResult = res.role ? `Mapped role: ${res.role}` : 'No role would be assigned (login would be denied).';
		} catch (e) {
			oidcTestResult = `Error: ${e instanceof Error ? e.message : String(e)}`;
		} finally {
			oidcTesting = false;
		}
	}

	function addRoleMapping() {
		if (!oidc) return;
		oidc.role_mappings = [...oidc.role_mappings, { group: '', role: 'readonly' }];
	}

	function removeRoleMapping(idx: number) {
		if (!oidc) return;
		oidc.role_mappings = oidc.role_mappings.filter((_, i) => i !== idx);
	}

	function suggestedRedirectUri(): string {
		if (typeof window === 'undefined') return '';
		return `${window.location.origin}/api/auth/oidc/callback`;
	}

	const client = getClient();

	onMount(async () => {
		await Promise.all([
			refresh(),
			client.call<AuthMe>('auth.me').then((identity) => {
				canMutateSmbIdentities = hasUnscopedMutationAccess(identity.role, identity.scoped);
			}).catch(() => { canMutateSmbIdentities = false; }),
		]);
		loadOidc();
		loading = false;
	});

	async function refresh() {
		await withToast(async () => {
			[users, apiTokens, filesystems, systemUsers, groups, webauthnCreds, webauthnConfig] = await Promise.all([
				client.call<UserInfo[]>('auth.list_users'),
				client.call<ApiTokenInfo[]>('auth.token.list'),
				client.call<Filesystem[]>('fs.list'),
				client.call<SystemUser[]>('smb.user.list').catch(() => [] as SystemUser[]),
				client.call<SmbGroup[]>('smb.group.list').catch(() => [] as SmbGroup[]),
				client.call<WebauthnCredentialSummary[]>('auth.webauthn.list').catch(() => [] as WebauthnCredentialSummary[]),
				client.call<WebauthnConfigInfo>('auth.webauthn.config').catch(() => null),
			]);
		});
	}

	async function webauthnRegister(e: SubmitEvent) {
		e.preventDefault();
		const label = webauthnLabel.trim();
		if (!label) return;
		webauthnRegistering = true;
		webauthnRegisterError = null;
		try {
			const start = await client.call<WebauthnRegisterStart>(
				'auth.webauthn.register.start',
				{ label },
			);
			// simplewebauthn handles the WebAuthn JSON ↔ ArrayBuffer
			// conversion both ways. The engine sends webauthn-rs's
			// `CreationChallengeResponse` shape directly — same JSON
			// shape simplewebauthn accepts.
			const response = await startRegistration({
				optionsJSON: (start.creation_options as { publicKey?: unknown }).publicKey
					?? start.creation_options,
			} as Parameters<typeof startRegistration>[0]);
			await withToast(
				() => client.call('auth.webauthn.register.finish', {
					registration_id: start.registration_id,
					response,
				}),
				`Security key "${label}" registered`,
			);
			webauthnLabel = '';
			webauthnShowAdd = false;
			await refresh();
		} catch (err) {
			// Surface inline so the message is read where the operator
			// is looking. The fallback-factor error (no password +
			// no OIDC) and the user-dismissed-prompt error read very
			// differently; the inline panel gives both room to be
			// informative without truncating into a toast.
			webauthnRegisterError = err instanceof Error ? err.message : String(err);
		} finally {
			webauthnRegistering = false;
		}
	}

	async function webauthnResetForUser(target: UserInfo) {
		const ok = await confirm(
			'Reset security keys',
			`Remove every registered security key for "${target.username}"? They'll need to sign in via password or SSO and re-register a key.`,
			{ confirmLabel: 'Reset' },
		);
		if (!ok) return;
		webauthnResetting = target.username;
		try {
			const result = await withToast(
				() => client.call<{ removed: number }>('auth.webauthn.reset_for_user', {
					username: target.username,
				}),
				`Security keys for "${target.username}" reset`,
			);
			if (result !== undefined) {
				await refresh();
			}
		} finally {
			webauthnResetting = null;
		}
	}

	async function webauthnDelete(cred: WebauthnCredentialSummary) {
		const ok = await confirm(
			'Delete security key',
			`Delete "${cred.label}"? You won't be able to use it to sign in again.`,
			{ confirmLabel: 'Delete' },
		);
		if (!ok) return;
		webauthnDeleting = cred.credential_id;
		try {
			await withToast(
				() => client.call('auth.webauthn.delete', {
					credential_id: cred.credential_id,
				}),
				`Security key "${cred.label}" deleted`,
			);
			await refresh();
		} finally {
			webauthnDeleting = null;
		}
	}

	function webauthnFormatDate(unix: number): string {
		return new Date(unix * 1000).toLocaleString();
	}

	async function createUser() {
		if (!newUsername || !newPassword || !newPasswordConfirm) { createUserTried = true; return; }
		if (newPassword.length < 8) { createUserTried = true; return; }
		if (newPassword !== newPasswordConfirm) { createUserTried = true; return; }
		if (newRole === 'user' && (!newFilePrincipal.trim() || newFilePrincipalError)) { createUserTried = true; return; }
		createUserTried = false;
		const ok = await withToast(
			() => client.call('auth.create_user', {
				username: newUsername,
				password: newPassword,
				role: newRole,
				...(newRole === 'user' ? { file_principal: newFilePrincipal.trim() } : {}),
			}),
			`User "${newUsername}" created`
		);
		if (ok !== undefined) {
			showCreate = false;
			newUsername = '';
			newPassword = '';
			newPasswordConfirm = '';
			newRole = 'readonly';
			newFilePrincipal = '';
			createUserTried = false;
			await refresh();
		}
	}

	async function deleteUser(username: string) {
		if (!await confirm(`Delete user "${username}"?`, 'All their sessions will be revoked.')) return;
		await withToast(
			() => client.call('auth.delete_user', { username }),
			`User "${username}" deleted`
		);
		await refresh();
	}

	async function changePassword() {
		if (!pwUser) return;
		if (!pwNew || !pwConfirm) { changePwTried = true; return; }
		if (pwNew.length < 8) { changePwTried = true; return; }
		if (pwNew !== pwConfirm) { changePwTried = true; return; }
		changePwTried = false;
		const ok = await withToast(
			() => client.call('auth.change_password', {
				username: pwUser,
				new_password: pwNew,
			}),
			`Password changed for "${pwUser}"`
		);
		if (ok !== undefined) {
			pwUser = null;
			pwNew = '';
			pwConfirm = '';
			changePwTried = false;
		}
	}

	async function createToken() {
		if (!newTokenName) { newTokenTried = true; return; }
		newTokenTried = false;
		const expires_in_secs = newTokenExpiry ? parseInt(newTokenExpiry) : null;
		const allowed_ips = newTokenAllowedIPs.trim()
			? newTokenAllowedIPs.split(',').map(ip => ip.trim()).filter(Boolean)
			: [];
		const result = await withToast(
			() => client.call<ApiTokenCreated>('auth.token.create', {
				name: newTokenName,
				role: newTokenRole,
				filesystem: newTokenFs || null,
				expires_in_secs,
				allowed_ips,
			}),
			`API token "${newTokenName}" created`
		);
		if (result !== undefined) {
			createdToken = result;
			showCreateToken = false;
			newTokenName = '';
			newTokenRole = 'operator';
			newTokenTried = false;
			newTokenFs = '';
			newTokenExpiry = '';
			newTokenAllowedIPs = '';
			await refresh();
		}
	}

	async function deleteToken(id: string, name: string) {
		if (!await confirm(`Revoke token "${name}"?`)) return;
		await withToast(
			() => client.call('auth.token.delete', { id }),
			`API token "${name}" revoked`
		);
		await refresh();
	}

	async function copyToken() {
		if (!createdToken) return;
		await navigator.clipboard.writeText(createdToken.token);
		tokenCopied = true;
		setTimeout(() => tokenCopied = false, 2000);
	}

	async function createGroup() {
		if (!newGroupName.trim()) { newGroupTried = true; return; }
		newGroupTried = false;
		const ok = await withToast(
			() => client.call('smb.group.create', { name: newGroupName.trim() }),
			`Group "${newGroupName}" created`
		);
		if (ok !== undefined) {
			showCreateGroup = false;
			newGroupName = '';
			newGroupTried = false;
			await refresh();
		}
	}

	async function deleteGroup(name: string) {
		if (!await confirm(`Delete group "${name}"?`, 'Users in this group will lose access to shares that reference it.')) return;
		await withToast(
			() => client.call('smb.group.delete', { name }),
			`Group "${name}" deleted`
		);
		await refresh();
	}

	async function addMember() {
		if (!addMemberGroup || !addMemberUser) return;
		await withToast(
			() => client.call('smb.group.add_member', { group: addMemberGroup, user: addMemberUser }),
			`Added "${addMemberUser}" to "${addMemberGroup}"`
		);
		addMemberUser = '';
		addMemberGroup = null;
		await refresh();
	}

	async function removeMember(group: string, user: string) {
		await withToast(
			() => client.call('smb.group.remove_member', { group, user }),
			`Removed "${user}" from "${group}"`
		);
		await refresh();
	}

	async function createSystemUser() {
		if (!newSysUsername || !newSysPassword || newSysPassword !== newSysPasswordConfirm) return;
		creatingSysUser = true;
		const ok = await withToast(
			() => client.call('smb.user.create', { username: newSysUsername, password: newSysPassword }),
			`System user "${newSysUsername}" created`
		);
		if (ok !== undefined) {
			// Add to selected groups
			for (const group of newSysGroups) {
				await client.call('smb.group.add_member', { group, user: newSysUsername }).catch(() => {});
			}
			showCreateSystemUser = false;
			newSysUsername = '';
			newSysPassword = '';
			newSysPasswordConfirm = '';
			newSysSmbAccess = true;
			newSysGroups = [];
			await refresh();
		}
		creatingSysUser = false;
	}

	async function deleteSystemUser(username: string) {
		if (!await confirm(`Delete system user "${username}"?`, 'The user will lose access to all protocol shares.')) return;
		await withToast(() => client.call('smb.user.delete', { username }), `System user "${username}" deleted`);
		await refresh();
	}

	async function changeSysPassword() {
		if (!sysPwUser) return;
		if (!sysPwNew || !sysPwConfirm) { sysPwTried = true; return; }
		if (sysPwNew !== sysPwConfirm) { sysPwTried = true; return; }
		sysPwTried = false;
		await withToast(
			() => client.call('smb.user.set_password', { username: sysPwUser, password: sysPwNew }),
			`Password changed for "${sysPwUser}"`
		);
		sysPwUser = null;
		sysPwNew = '';
		sysPwConfirm = '';
		sysPwTried = false;
	}

	function formatDate(ts: number): string {
		return new Date(ts * 1000).toLocaleDateString();
	}
</script>


<!-- Tab bar -->
<div class="mb-6 flex border-b border-border">
	<button
		onclick={() => activeTab = 'users'}
		class="px-4 py-2 text-sm font-medium transition-colors {activeTab === 'users'
			? 'border-b-2 border-primary text-foreground'
			: 'text-muted-foreground hover:text-foreground'}"
	>Users &amp; Groups</button>
	<button
		onclick={() => activeTab = 'tokens'}
		class="px-4 py-2 text-sm font-medium transition-colors {activeTab === 'tokens'
			? 'border-b-2 border-primary text-foreground'
			: 'text-muted-foreground hover:text-foreground'}"
	>Tokens &amp; Keys</button>
	<button
		onclick={() => activeTab = 'sso'}
		class="px-4 py-2 text-sm font-medium transition-colors {activeTab === 'sso'
			? 'border-b-2 border-primary text-foreground'
			: 'text-muted-foreground hover:text-foreground'}"
	>Single Sign-On</button>
</div>

{#if activeTab === 'users'}

<h2 class="mb-3 text-xl font-semibold">WebUI Users</h2>
<p class="mb-4 text-sm text-muted-foreground">
	Login accounts for system management or the personal file portal. File portal accounts must be bound explicitly to an existing SMB or domain principal.
</p>

<div class="mb-4">
	<Button size="sm" onclick={() => showCreate = !showCreate}>
		{showCreate ? 'Cancel' : 'Create User'}
	</Button>
</div>

{#if showCreate}
	<Card class="mb-6 max-w-md">
		<CardContent class="pt-6">
			<h3 class="mb-4 text-lg font-semibold">New User</h3>
			{const newUserPwTooShort = $derived(!!newPassword && newPassword.length < 8)}
			{const newUserPwMismatch = $derived(!!newPasswordConfirm && newPassword !== newPasswordConfirm)}
			<div class="mb-4">
				<Label for="new-username">Username {#if !newUsername && createUserTried}<span class="text-xs font-normal text-amber-500">required</span>{/if}</Label>
				<Input id="new-username" bind:value={newUsername} placeholder="johndoe" autocomplete="off" class="mt-1 {requiredFieldCls(!newUsername, createUserTried)}" />
			</div>
			<div class="mb-4">
				<Label for="new-password">Password {#if !newPassword && createUserTried}<span class="text-xs font-normal text-amber-500">required</span>{/if}</Label>
				<Input id="new-password" type="password" bind:value={newPassword} placeholder="Min 8 characters" autocomplete="new-password" class="mt-1 {requiredFieldCls(!newPassword, createUserTried) || requiredFieldCls(newUserPwTooShort)}" />
				{#if newUserPwTooShort}
					<span class="mt-1 block text-xs text-destructive">At least 8 characters required</span>
				{/if}
			</div>
			<div class="mb-4">
				<Label for="new-password-confirm">Confirm Password {#if !newPasswordConfirm && createUserTried}<span class="text-xs font-normal text-amber-500">required</span>{/if}</Label>
				<Input id="new-password-confirm" type="password" bind:value={newPasswordConfirm} autocomplete="new-password" class="mt-1 {requiredFieldCls(!newPasswordConfirm, createUserTried) || requiredFieldCls(newUserPwMismatch)}" />
				{#if newUserPwMismatch}
					<span class="mt-1 block text-xs text-destructive">Passwords do not match</span>
				{/if}
			</div>
			<div class="mb-4">
				<Label for="new-role">Role</Label>
				<select id="new-role" bind:value={newRole} class="mt-1 h-9 w-full rounded-md border border-input bg-transparent px-3 text-sm">
					<option value="readonly">Read Only</option>
					<option value="admin">Admin</option>
					<option value="operator">Operator</option>
					<option value="user">User (Files Portal)</option>
				</select>
				<span class="mt-1 block text-xs text-muted-foreground">{newRoleDescription}</span>
			</div>
			{#if newRole === 'user'}
				<div class="mb-4">
					<Label for="new-file-principal">File Principal {#if !newFilePrincipal.trim() && createUserTried}<span class="text-xs font-normal text-amber-500">required</span>{/if}</Label>
					<Input id="new-file-principal" list="file-principal-options" bind:value={newFilePrincipal} placeholder="Select an SMB user or enter DOMAIN\\user" autocomplete="off" aria-invalid={!!newFilePrincipalError && (!!newFilePrincipal.trim() || createUserTried) ? 'true' : undefined} aria-describedby="new-file-principal-help" class="mt-1 {requiredFieldCls(!newFilePrincipal.trim(), createUserTried) || requiredFieldCls(!!newFilePrincipal.trim() && !!newFilePrincipalError)}" />
					<datalist id="file-principal-options">
						{#each systemUsers as systemUser (systemUser.username)}
							<option value={systemUser.username}>{systemUser.username} (local SMB user)</option>
						{/each}
					</datalist>
					{#if newFilePrincipalError && (newFilePrincipal.trim() || createUserTried)}
						<span id="new-file-principal-help" class="mt-1 block text-xs text-destructive">{newFilePrincipalError}</span>
					{:else}
						<span id="new-file-principal-help" class="mt-1 block text-xs text-muted-foreground">Choose a local SMB user above, or enter the exact existing domain principal. The username is never inferred.</span>
					{/if}
				</div>
			{/if}
			<!-- Stays enabled; createUser validates and triggers the amber
			     decoration on a missing-field click. -->
			<Button onclick={createUser}>Create</Button>
		</CardContent>
	</Card>
{/if}

{#if loading}
	<p class="text-muted-foreground">Loading...</p>
{:else if users.length === 0}
	<p class="text-muted-foreground">No users configured.</p>
{:else}
	<div class="mb-10 overflow-x-auto">
	<table class="w-full text-sm">
		<thead>
			<tr>
				<SortTh label="Username" active={userSortKey === 'username'} dir={userSortDir} onclick={() => toggleUserSort('username')} />
				<SortTh label="Role" active={userSortKey === 'role'} dir={userSortDir} onclick={() => toggleUserSort('role')} />
				<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">File Principal</th>
				<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground w-px whitespace-nowrap">Actions</th>
			</tr>
		</thead>
		<tbody>
			{#each sortedUsers as user}
				<tr class="border-b border-border">
					<td class="p-3"><strong>{user.username}</strong></td>
					<td class="p-3">
						<Badge variant="secondary" class={
							user.role === 'admin' ? 'bg-blue-950 text-blue-400' :
							user.role === 'operator' ? 'bg-amber-950 text-amber-400' :
							user.role === 'user' ? 'bg-emerald-950 text-emerald-400' : ''
						}>
							{user.role === 'admin' ? 'Admin' : user.role === 'operator' ? 'Operator' : user.role === 'user' ? 'User' : 'Read Only'}
						</Badge>
					</td>
					<td class="p-3 font-mono text-xs text-muted-foreground">{user.role === 'user' ? (user.file_principal ?? 'Missing') : '-'}</td>
					<td class="p-3">
						<div class="flex gap-2">
							<Button variant="secondary" size="xs" onclick={() => { pwUser = user.username; pwNew = ''; pwConfirm = ''; }}>
								Change Password
							</Button>
							{#if (user.webauthn_credential_count ?? 0) > 0}
								<!-- Admin recovery for the "lost every security key"
									 case. Visible only on rows that actually have
									 keys to reset; the button is a no-op otherwise
									 and clutters the row. Engine enforces admin-
									 only on the server side. -->
								<Button
									variant="secondary"
									size="xs"
									disabled={webauthnResetting === user.username}
									onclick={() => webauthnResetForUser(user)}
									title="Remove all WebAuthn credentials for this user"
								>
									{webauthnResetting === user.username ? 'Resetting…' : `Reset Keys (${user.webauthn_credential_count})`}
								</Button>
							{/if}
							{#if !(user.role === 'admin' && users.filter(u => u.role === 'admin').length === 1)}
								<Button variant="destructive" size="xs" onclick={() => deleteUser(user.username)}>Delete</Button>
							{/if}
						</div>
					</td>
				</tr>
			{/each}
		</tbody>
	</table>
	</div>
{/if}


<!-- System Users -->
<h2 class="mb-3 text-xl font-semibold">System Users</h2>
<p class="mb-4 text-sm text-muted-foreground">
	Linux users for protocol access (SMB). Create users here, then reference them in share "Valid Users" for authenticated access.
</p>
{#if !canMutateSmbIdentities}
	<p class="mb-4 text-sm text-amber-500">An unscoped Operator or Admin session is required to change SMB identities.</p>
{/if}

<div class="mb-4">
	<Button size="sm" onclick={() => showCreateSystemUser = !showCreateSystemUser} disabled={!canMutateSmbIdentities}>
		{showCreateSystemUser ? 'Cancel' : 'Create System User'}
	</Button>
</div>

{#if showCreateSystemUser}
	<Card class="mb-6 max-w-md">
		<CardContent class="pt-6">
			<h3 class="mb-4 text-lg font-semibold">New System User</h3>
			<div class="mb-4">
				<Label for="sys-username">Username</Label>
				<Input id="sys-username" bind:value={newSysUsername} placeholder="nasty-csi" autocomplete="off" class="mt-1" />
			</div>
			<div class="mb-4">
				<Label for="sys-password">Password</Label>
				<Input id="sys-password" type="password" bind:value={newSysPassword} autocomplete="new-password" class="mt-1" />
			</div>
			<div class="mb-4">
				<Label for="sys-password-confirm">Confirm Password</Label>
				<Input id="sys-password-confirm" type="password" bind:value={newSysPasswordConfirm} autocomplete="new-password" class="mt-1" />
				{#if newSysPasswordConfirm && newSysPassword !== newSysPasswordConfirm}
					<span class="mt-1 block text-xs text-destructive">Passwords do not match</span>
				{/if}
			</div>
			{#if groups.length > 0}
				<div class="mb-4">
					<h4 class="mb-2 text-sm font-medium">Add to Groups</h4>
					<div class="flex flex-wrap gap-2">
						{#each groups as group}
							<label class="flex items-center gap-1.5 text-sm cursor-pointer rounded border border-border px-2 py-1 hover:bg-muted/30">
								<input type="checkbox" class="rounded border-input"
									onchange={(e) => {
										const checked = (e.target as HTMLInputElement).checked;
										if (checked) newSysGroups = [...newSysGroups, group.name];
										else newSysGroups = newSysGroups.filter(g => g !== group.name);
									}}
									checked={newSysGroups.includes(group.name)}
								/>
								{group.name}
							</label>
						{/each}
					</div>
				</div>
			{/if}
			<Button onclick={createSystemUser} disabled={!canMutateSmbIdentities || creatingSysUser || !newSysUsername || !newSysPassword || newSysPassword !== newSysPasswordConfirm}>
				{creatingSysUser ? 'Creating…' : 'Create'}
			</Button>
		</CardContent>
	</Card>
{/if}

{#if !loading}
	{#if systemUsers.length === 0}
		<p class="text-sm text-muted-foreground">No system users configured.</p>
	{:else}
		<table class="w-full text-sm">
			<thead>
				<tr>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Username</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">UID</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Access</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground w-px whitespace-nowrap">Actions</th>
				</tr>
			</thead>
			<tbody>
				{#each systemUsers as user}
					{const userGroups = $derived(groups.filter(g => g.members.includes(user.username)))}
					<tr class="border-b border-border cursor-pointer hover:bg-muted/20" onclick={() => expandedUser = expandedUser === user.username ? null : user.username}>
						<td class="p-3 font-mono text-xs"><strong>{user.username}</strong></td>
						<td class="p-3 text-xs text-muted-foreground">{user.uid}</td>
						<td class="p-3">
							<Badge variant="secondary" class="bg-blue-950 text-blue-400">SMB</Badge>
							{#each userGroups as g}
								<Badge variant="secondary" class="ml-1 text-[0.6rem]">@{g.name}</Badge>
							{/each}
						</td>
						<td class="p-3" onclick={(e) => e.stopPropagation()}>
							<div class="flex gap-2">
								<Button variant="secondary" size="xs" onclick={() => { sysPwUser = user.username; sysPwNew = ''; sysPwConfirm = ''; }} disabled={!canMutateSmbIdentities}>
									Change Password
								</Button>
								<Button variant="destructive" size="xs" onclick={() => deleteSystemUser(user.username)} disabled={!canMutateSmbIdentities}>Delete</Button>
							</div>
						</td>
					</tr>
					{#if expandedUser === user.username && groups.length > 0}
						<tr class="border-b border-border bg-muted/20">
							<td colspan="4" class="p-3">
								<span class="text-xs font-medium text-muted-foreground">Groups:</span>
								<div class="mt-1 flex flex-wrap gap-2">
									{#each groups as group}
										{const isMember = $derived(group.members.includes(user.username))}
										<label class="flex items-center gap-1.5 text-sm cursor-pointer rounded border px-2 py-1 transition-colors {isMember ? 'border-blue-500/40 bg-blue-500/10' : 'border-border hover:bg-muted/30'}">
											<input type="checkbox" class="rounded border-input"
												checked={isMember}
												disabled={!canMutateSmbIdentities}
												onchange={async (e) => {
													if (isMember) {
														// Removing membership via a checkbox toggle is
														// easy to misclick. Confirm before yanking the
														// user out of an SMB group — depending on the
														// share's valid_users list, this can sever
														// their access entirely.
														if (!await confirm(
															`Remove ${user.username} from ${group.name}?`,
															`Any SMB shares that restrict access to the ${group.name} group will become unreachable for this user until they're re-added.`,
														)) {
															// Operator canceled — revert the checkbox
															// (Svelte's onchange already flipped it).
															(e.currentTarget as HTMLInputElement).checked = true;
															return;
														}
														await withToast(() => client.call('smb.group.remove_member', { group: group.name, user: user.username }), `Removed from ${group.name}`);
													} else {
														await withToast(() => client.call('smb.group.add_member', { group: group.name, user: user.username }), `Added to ${group.name}`);
													}
													await refresh();
												}}
											/>
											{group.name}
										</label>
									{/each}
								</div>
							</td>
						</tr>
					{/if}
				{/each}
			</tbody>
		</table>
	{/if}
{/if}

<!-- Change System User Password Dialog -->
<Dialog.Root open={sysPwUser !== null} onOpenChange={(open) => { if (!open) sysPwUser = null; }}>
	<Dialog.Content>
		<Dialog.Header>
			<Dialog.Title>Change Password for "{sysPwUser}"</Dialog.Title>
		</Dialog.Header>
		{const sysPwMismatch = $derived(!!sysPwConfirm && sysPwNew !== sysPwConfirm)}
		<div class="mb-4">
			<Label for="sys-pw-new">New Password {#if !sysPwNew && sysPwTried}<span class="text-xs font-normal text-amber-500">required</span>{/if}</Label>
			<Input id="sys-pw-new" type="password" bind:value={sysPwNew} autocomplete="new-password" class="mt-1 {requiredFieldCls(!sysPwNew, sysPwTried)}" />
		</div>
		<div class="mb-4">
			<Label for="sys-pw-confirm">Confirm Password {#if !sysPwConfirm && sysPwTried}<span class="text-xs font-normal text-amber-500">required</span>{/if}</Label>
			<Input id="sys-pw-confirm" type="password" bind:value={sysPwConfirm} autocomplete="new-password" class="mt-1 {requiredFieldCls(!sysPwConfirm, sysPwTried) || requiredFieldCls(sysPwMismatch)}" />
			{#if sysPwMismatch}
				<span class="mt-1 block text-xs text-destructive">Passwords do not match</span>
			{/if}
		</div>
		<Dialog.Footer>
			<Button size="sm" onclick={changeSysPassword} disabled={!canMutateSmbIdentities}>
				Change Password
			</Button>
			<Button variant="secondary" size="sm" onclick={() => sysPwUser = null}>Cancel</Button>
		</Dialog.Footer>
	</Dialog.Content>
</Dialog.Root>

<!-- Groups -->
<h2 class="mb-3 text-xl font-semibold">Groups</h2>
<p class="mb-4 text-sm text-muted-foreground">
	Groups for share access control. Add system users to a group, then reference <code>@groupname</code> in share "Valid Users".
</p>

<div class="mb-4">
	<Button size="sm" onclick={() => showCreateGroup = !showCreateGroup} disabled={!canMutateSmbIdentities}>
		{showCreateGroup ? 'Cancel' : 'Create Group'}
	</Button>
</div>

{#if showCreateGroup}
	<Card class="mb-4 max-w-md">
		<CardContent class="pt-4 space-y-3">
			<div>
				<Label for="group-name">Group Name {#if !newGroupName.trim() && newGroupTried}<span class="text-xs font-normal text-amber-500">required</span>{/if}</Label>
				<Input id="group-name" bind:value={newGroupName} placeholder="e.g. engineering" class="mt-1 {requiredFieldCls(!newGroupName.trim(), newGroupTried)}" />
			</div>
			<Button size="sm" onclick={createGroup} disabled={!canMutateSmbIdentities}>Create</Button>
		</CardContent>
	</Card>
{/if}

{#if groups.length === 0 && !showCreateGroup}
	<p class="mb-6 text-sm text-muted-foreground">No groups configured.</p>
{:else if groups.length > 0}
	<table class="mb-6 w-full text-sm">
		<thead>
			<tr>
				<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Group Name</th>
				<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">GID</th>
				<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Members</th>
				<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground w-px whitespace-nowrap">Actions</th>
			</tr>
		</thead>
		<tbody>
			{#each groups as group}
				<tr class="border-b border-border cursor-pointer hover:bg-muted/20" onclick={() => expandedGroup = expandedGroup === group.name ? null : group.name}>
					<td class="p-3 font-mono text-xs"><strong>{group.name}</strong></td>
					<td class="p-3 text-xs text-muted-foreground">{group.gid}</td>
					<td class="p-3">
						{#if group.members.length > 0}
							{#each group.members as member}
								<Badge variant="secondary" class="mr-1 text-[0.6rem]">{member}</Badge>
							{/each}
						{:else}
							<span class="text-xs text-muted-foreground">No members</span>
						{/if}
					</td>
					<td class="p-3" onclick={(e) => e.stopPropagation()}>
						<Button variant="destructive" size="xs" onclick={() => deleteGroup(group.name)} disabled={!canMutateSmbIdentities}>Delete</Button>
					</td>
				</tr>
				{#if expandedGroup === group.name}
					<tr class="border-b border-border bg-muted/20">
						<td colspan="4" class="p-3">
							<span class="text-xs font-medium text-muted-foreground">Members:</span>
							{#if group.members.length > 0}
								<div class="mt-1 flex flex-wrap gap-2 mb-3">
									{#each group.members as member}
										<span class="flex items-center gap-1 rounded-md border border-border px-2 py-1 text-xs">
											{member}
											<button class="ml-1 text-muted-foreground hover:text-destructive disabled:cursor-not-allowed disabled:opacity-50" onclick={() => removeMember(group.name, member)} title="Remove" disabled={!canMutateSmbIdentities}>&times;</button>
										</span>
									{/each}
								</div>
							{:else}
								<p class="mt-1 mb-3 text-xs text-muted-foreground">No members yet.</p>
							{/if}
							{#if addMemberGroup === group.name}
								<div class="flex items-center gap-2">
									<select bind:value={addMemberUser} class="h-8 rounded-md border border-input bg-transparent px-2 text-sm">
										<option value="">Select user...</option>
										{#each systemUsers.filter(u => !group.members.includes(u.username)) as user}
											<option value={user.username}>{user.username}</option>
										{/each}
									</select>
									<Button size="xs" onclick={addMember} disabled={!canMutateSmbIdentities || !addMemberUser}>Add</Button>
									<Button size="xs" variant="secondary" onclick={() => addMemberGroup = null}>Cancel</Button>
								</div>
							{:else}
								<Button size="xs" variant="secondary" onclick={() => addMemberGroup = group.name} disabled={!canMutateSmbIdentities}>Add Member</Button>
							{/if}
						</td>
					</tr>
				{/if}
			{/each}
		</tbody>
	</table>
{/if}

<!-- Change Password Dialog -->
<Dialog.Root open={pwUser !== null} onOpenChange={(open) => { if (!open) pwUser = null; }}>
	<Dialog.Content>
		<Dialog.Header>
			<Dialog.Title>Change Password for "{pwUser}"</Dialog.Title>
		</Dialog.Header>
		{const pwTooShort = $derived(!!pwNew && pwNew.length < 8)}
		{const pwMismatch = $derived(!!pwConfirm && pwNew !== pwConfirm)}
		<div class="mb-4">
			<Label for="pw-new">New Password {#if !pwNew && changePwTried}<span class="text-xs font-normal text-amber-500">required</span>{/if}</Label>
			<Input id="pw-new" type="password" bind:value={pwNew} placeholder="Min 8 characters" autocomplete="new-password" class="mt-1 {requiredFieldCls(!pwNew, changePwTried) || requiredFieldCls(pwTooShort)}" />
			{#if pwTooShort}
				<span class="mt-1 block text-xs text-destructive">At least 8 characters required</span>
			{/if}
		</div>
		<div class="mb-4">
			<Label for="pw-confirm">Confirm Password {#if !pwConfirm && changePwTried}<span class="text-xs font-normal text-amber-500">required</span>{/if}</Label>
			<Input id="pw-confirm" type="password" bind:value={pwConfirm} autocomplete="new-password" class="mt-1 {requiredFieldCls(!pwConfirm, changePwTried) || requiredFieldCls(pwMismatch)}" />
			{#if pwMismatch}
				<span class="mt-1 block text-xs text-destructive">Passwords do not match</span>
			{/if}
		</div>
		<Dialog.Footer>
			<Button size="sm" onclick={changePassword}>
				Change Password
			</Button>
			<Button variant="secondary" size="sm" onclick={() => pwUser = null}>Cancel</Button>
		</Dialog.Footer>
	</Dialog.Content>
</Dialog.Root>

{:else if activeTab === 'tokens'}

<!-- API Tokens (admin-managed long-lived credentials) -->
<h2 class="mb-3 text-xl font-semibold">API Tokens</h2>
<div class="mb-4 flex items-center gap-3">
	<Button size="sm" onclick={() => showCreateToken = !showCreateToken}>
		{showCreateToken ? 'Cancel' : 'Create Token'}
	</Button>
</div>
<p class="mb-4 text-sm text-muted-foreground">Long-lived tokens for programmatic access (e.g. k8s CSI driver). Tokens do not expire and are not tied to a user session.</p>

{#if showCreateToken}
	<Card class="mb-6 max-w-md">
		<CardContent class="pt-6">
			<h3 class="mb-4 text-lg font-semibold">New API Token</h3>
			<div class="mb-4">
				<Label for="token-name">Name {#if !newTokenName && newTokenTried}<span class="text-xs font-normal text-amber-500">required</span>{/if}</Label>
				<Input id="token-name" bind:value={newTokenName} placeholder="e.g. k8s-cluster" autocomplete="off" class="mt-1 {requiredFieldCls(!newTokenName, newTokenTried)}" />
			</div>
			<div class="mb-4">
				<Label for="token-role">Role</Label>
				<select id="token-role" bind:value={newTokenRole} class="mt-1 h-9 w-full rounded-md border border-input bg-transparent px-3 text-sm">
					<option value="operator">Operator (subvolumes &amp; snapshots only)</option>
					<option value="readonly">Read Only</option>
					<option value="admin">Admin</option>
				</select>
			</div>
			<div class="mb-4">
				<Label for="token-fs">Filesystem Restriction</Label>
				<select id="token-fs" bind:value={newTokenFs} class="mt-1 h-9 w-full rounded-md border border-input bg-transparent px-3 text-sm">
					<option value="">All filesystems</option>
					{#each filesystems as fs}
						<option value={fs.name}>{fs.name}</option>
					{/each}
				</select>
				<span class="mt-1 block text-xs text-muted-foreground">Restrict this token to a single filesystem's subvolumes</span>
			</div>
			<div class="mb-4">
				<Label for="token-expiry">Expiration</Label>
				<select id="token-expiry" bind:value={newTokenExpiry} class="mt-1 h-9 w-full rounded-md border border-input bg-transparent px-3 text-sm">
					<option value="">Never</option>
					<option value="86400">1 day</option>
					<option value="604800">7 days</option>
					<option value="2592000">30 days</option>
					<option value="7776000">90 days</option>
					<option value="31536000">1 year</option>
				</select>
			</div>
			<div class="mb-4">
				<Label for="token-ips">Allowed IPs</Label>
				<Input id="token-ips" bind:value={newTokenAllowedIPs} placeholder="e.g. 10.10.10.100, 192.168.1.50" autocomplete="off" class="mt-1" />
				<span class="mt-1 block text-xs text-muted-foreground">Comma-separated. Leave empty to allow any IP.</span>
			</div>
			<Button onclick={createToken}>Create Token</Button>
		</CardContent>
	</Card>
{/if}

{#if !loading}
	{#if apiTokens.length === 0}
		<p class="mb-10 text-sm text-muted-foreground">No API tokens configured.</p>
	{:else}
		<table class="mb-10 w-full text-sm">
			<thead>
				<tr>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Name</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Role</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Filesystem</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Created</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Expires</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground">Allowed IPs</th>
					<th class="border-b-2 border-border p-3 text-left text-xs uppercase text-muted-foreground w-px whitespace-nowrap">Actions</th>
				</tr>
			</thead>
			<tbody>
				{#each apiTokens as token}
					<tr class="border-b border-border">
						<td class="p-3 font-mono text-xs">{token.name}</td>
						<td class="p-3">
							<Badge variant="secondary" class={
								token.role === 'admin' ? 'bg-blue-950 text-blue-400' :
								token.role === 'operator' ? 'bg-amber-950 text-amber-400' : ''
							}>
								{token.role === 'admin' ? 'Admin' : token.role === 'operator' ? 'Operator' : 'Read Only'}
							</Badge>
						</td>
						<td class="p-3 font-mono text-xs text-muted-foreground">{token.filesystem ?? '—'}</td>
						<td class="p-3 text-xs text-muted-foreground">{formatDate(token.created_at)}</td>
						<td class="p-3 text-xs {token.expires_at && token.expires_at * 1000 < Date.now() ? 'text-destructive' : 'text-muted-foreground'}">
							{token.expires_at ? formatDate(token.expires_at) : '—'}
						</td>
						<td class="p-3 font-mono text-xs text-muted-foreground">
							{token.allowed_ips?.length ? token.allowed_ips.join(', ') : 'Any'}
						</td>
						<td class="p-3">
							<Button variant="destructive" size="xs" onclick={() => deleteToken(token.id, token.name)}>Revoke</Button>
						</td>
					</tr>
				{/each}
			</tbody>
		</table>
	{/if}
{/if}

<!-- New Token Created Dialog -->
<Dialog.Root open={createdToken !== null} onOpenChange={(open) => { if (!open) createdToken = null; }}>
	<Dialog.Content>
		<Dialog.Header>
			<Dialog.Title>API Token Created</Dialog.Title>
		</Dialog.Header>
		<p class="mb-3 text-sm text-muted-foreground">
			Copy this token now — it will not be shown again.
		</p>
		{#if createdToken}
			<div class="mb-4 rounded-lg border border-border bg-secondary p-3">
				<p class="mb-1 text-xs text-muted-foreground">Token for <strong>{createdToken.name}</strong></p>
				<code class="break-all text-xs">{createdToken.token}</code>
			</div>
		{/if}
		<Dialog.Footer>
			<Button size="sm" onclick={copyToken}>{tokenCopied ? 'Copied!' : 'Copy to Clipboard'}</Button>
			<Button variant="secondary" size="sm" onclick={() => createdToken = null}>Close</Button>
		</Dialog.Footer>
	</Dialog.Content>
</Dialog.Root>

<!-- Security Keys (current user, self-managed WebAuthn credentials) -->
<h2 class="mb-3 text-xl font-semibold">Security Keys</h2>
<p class="mb-4 text-sm text-muted-foreground">
	Register a hardware key (YubiKey, Solo 2, Trezor), a platform
	authenticator (Touch ID, Windows Hello), or a syncable passkey.
	Sign-in via security key arrives in a follow-up; for now,
	registration only.
</p>

{#if !webauthnBrowserSupported}
	<div class="mb-3 rounded border border-amber-700/40 bg-amber-950/40 px-3 py-2 text-xs text-amber-200">
		This browser doesn't expose the WebAuthn API. Use an up-to-date
		browser served over HTTPS to register security keys.
	</div>
{:else if webauthnOriginBlocker}
	<!-- Origin precheck — browser refuses `credentials.create` on
		 origins that can't satisfy the engine's pinned RP ID (IPs,
		 plain http://, hostname ≠ rp_id). Surface the real cause
		 inline so the operator switches origins instead of typing
		 a label and hitting a cryptic toast. -->
	<div class="mb-3 rounded border border-amber-700/40 bg-amber-950/40 px-3 py-2 text-xs text-amber-200">
		<strong>Can't register security keys on this origin.</strong>
		<div class="mt-1">{webauthnOriginBlocker}</div>
	</div>
{/if}

<div class="mb-4">
	{#if !webauthnShowAdd && webauthnCanRegister}
		<Button size="sm" onclick={() => (webauthnShowAdd = true)}>
			<Plus size={14} />
			Add security key
		</Button>
	{/if}
</div>

{#if webauthnShowAdd}
	<form onsubmit={webauthnRegister} class="mb-4 rounded border border-border bg-muted/20 p-4">
		<Label class="block text-xs font-medium" for="webauthn-label">
			Label (so you can recognise this key in the list)
		</Label>
		<Input
			id="webauthn-label"
			bind:value={webauthnLabel}
			placeholder="e.g. Personal YubiKey, Laptop Touch ID"
			class="mt-1"
			disabled={webauthnRegistering}
			maxlength={128}
			autocomplete="off"
		/>
		{#if webauthnRegisterError}
			<!-- Engine-side errors that the operator needs to see in
				 context: the fallback-factor refusal, label-too-long,
				 in-flight cap, etc. Toast wouldn't give them room to be
				 useful. -->
			<div class="mt-3 rounded border border-amber-700/40 bg-amber-950/40 px-3 py-2 text-xs text-amber-200">
				{webauthnRegisterError}
			</div>
		{/if}
		<div class="mt-3 flex gap-2">
			<Button type="submit" size="sm" disabled={webauthnRegistering || !webauthnLabel.trim()}>
				{#if webauthnRegistering}Tap your key…{:else}Register{/if}
			</Button>
			<Button
				type="button"
				size="sm"
				variant="secondary"
				disabled={webauthnRegistering}
				onclick={() => {
					webauthnShowAdd = false;
					webauthnLabel = '';
					webauthnRegisterError = null;
				}}
			>
				Cancel
			</Button>
		</div>
	</form>
{/if}

{#if webauthnCreds.length === 0}
	<p class="text-sm text-muted-foreground">No security keys registered.</p>
{:else}
	<table class="w-full text-sm">
		<thead>
			<tr class="text-left text-xs uppercase tracking-wide text-muted-foreground">
				<th class="pb-2 font-medium">Label</th>
				<th class="pb-2 font-medium">Added</th>
				<th class="pb-2 text-right font-medium">Actions</th>
			</tr>
		</thead>
		<tbody>
			{#each webauthnCreds as cred (cred.credential_id)}
				<tr class="border-t border-border/40">
					<td class="py-2"><strong>{cred.label}</strong></td>
					<td class="py-2 text-xs text-muted-foreground">{webauthnFormatDate(cred.created_at)}</td>
					<td class="py-2 text-right">
						<Button
							size="xs"
							variant="ghost"
							disabled={webauthnDeleting === cred.credential_id}
							onclick={() => webauthnDelete(cred)}
							title="Delete this security key"
						>
							<Trash2 size={14} />
						</Button>
					</td>
				</tr>
			{/each}
		</tbody>
	</table>
{/if}

{:else if activeTab === 'sso'}

<h2 class="mb-3 text-xl font-semibold">Single Sign-On (OIDC)</h2>
<p class="mb-4 text-sm text-muted-foreground">
	Authenticate WebUI users against an external OpenID Connect provider
	(Authelia, Keycloak, Pocket-ID, …). Local password login remains available
	as a breakglass path.
</p>

{#if !oidc}
	<p class="text-sm text-muted-foreground">Loading…</p>
{:else}
	<div class="max-w-3xl space-y-4 rounded-lg border border-border p-5">
		<label class="flex items-center gap-3">
			<input type="checkbox" bind:checked={oidc.enabled} />
			<span class="text-sm font-medium">Enable OIDC sign-in</span>
		</label>

		<div>
			<label class="block text-xs font-medium text-muted-foreground" for="oidc-issuer">Issuer URL</label>
			<input
				id="oidc-issuer"
				type="url"
				placeholder="https://auth.example.com"
				class="mt-1 w-full rounded-md border border-border bg-background px-3 py-2 text-sm"
				bind:value={oidc.issuer_url}
			/>
		</div>

		<div class="grid grid-cols-1 gap-4 md:grid-cols-2">
			<div>
				<label class="block text-xs font-medium text-muted-foreground" for="oidc-cid">Client ID</label>
				<input
					id="oidc-cid"
					type="text"
					class="mt-1 w-full rounded-md border border-border bg-background px-3 py-2 text-sm"
					bind:value={oidc.client_id}
				/>
			</div>
			<div>
				<label class="block text-xs font-medium text-muted-foreground" for="oidc-csec">
					Client Secret {#if oidcSecretSet}<span class="text-emerald-500">(stored)</span>{:else}<span class="text-amber-500">(unset)</span>{/if}
				</label>
				<input
					id="oidc-csec"
					type="password"
					placeholder={oidcSecretSet ? 'Leave blank to keep existing' : ''}
					class="mt-1 w-full rounded-md border border-border bg-background px-3 py-2 text-sm"
					bind:value={oidcSecretInput}
				/>
			</div>
		</div>

		<div>
			<label class="block text-xs font-medium text-muted-foreground" for="oidc-redir">Redirect URI</label>
			<div class="mt-1 flex gap-2">
				<input
					id="oidc-redir"
					type="url"
					class="flex-1 rounded-md border border-border bg-background px-3 py-2 text-sm"
					bind:value={oidc.redirect_uri}
				/>
				<Button size="sm" variant="outline" onclick={() => { if (oidc) oidc.redirect_uri = suggestedRedirectUri(); }}>
					Use this origin
				</Button>
			</div>
			<p class="mt-1 text-xs text-muted-foreground">Register this exact URI with your IdP.</p>
		</div>

		<div class="grid grid-cols-1 gap-4 md:grid-cols-2">
			<div>
				<label class="block text-xs font-medium text-muted-foreground" for="oidc-scopes">Scopes (space-separated)</label>
				<input
					id="oidc-scopes"
					type="text"
					class="mt-1 w-full rounded-md border border-border bg-background px-3 py-2 text-sm font-mono"
					value={oidc.scopes.join(' ')}
					oninput={(e) => { if (oidc) oidc.scopes = (e.currentTarget as HTMLInputElement).value.split(/\s+/).filter(Boolean); }}
				/>
			</div>
			<div>
				<label class="block text-xs font-medium text-muted-foreground" for="oidc-gclaim">Groups claim</label>
				<input
					id="oidc-gclaim"
					type="text"
					class="mt-1 w-full rounded-md border border-border bg-background px-3 py-2 text-sm font-mono"
					bind:value={oidc.groups_claim}
				/>
				<p class="mt-1 text-xs text-muted-foreground">Use dotted path for nested claims (e.g. <code>realm_access.roles</code>).</p>
			</div>
		</div>

		<div>
			<div class="mb-2 flex items-center justify-between">
				<label class="text-xs font-medium text-muted-foreground" for="oidc-rolemap">Role mappings (first match wins)</label>
				<Button size="xs" variant="outline" onclick={addRoleMapping}>+ Add</Button>
			</div>
			<div id="oidc-rolemap" class="space-y-2">
				{#each oidc.role_mappings as mapping, i}
					<div class="flex gap-2">
						<input
							type="text"
							placeholder="group name from IdP"
							class="flex-1 rounded-md border border-border bg-background px-3 py-2 text-sm font-mono"
							bind:value={mapping.group}
						/>
						<select
							class="rounded-md border border-border bg-background px-3 py-2 text-sm"
							bind:value={mapping.role}
						>
							<option value="admin">admin</option>
							<option value="operator">operator</option>
							<option value="readonly">readonly</option>
						</select>
						<Button size="sm" variant="ghost" onclick={() => removeRoleMapping(i)}>×</Button>
					</div>
				{/each}
				{#if oidc.role_mappings.length === 0}
					<p class="text-xs text-muted-foreground italic">No mappings — every login will fall through to the default role.</p>
				{/if}
			</div>
		</div>

		<div>
			<label class="block text-xs font-medium text-muted-foreground" for="oidc-default">Default role (no mapping match)</label>
			<select
				id="oidc-default"
				class="mt-1 rounded-md border border-border bg-background px-3 py-2 text-sm"
				value={oidc.default_role ?? ''}
				onchange={(e) => { if (oidc) oidc.default_role = (e.currentTarget as HTMLSelectElement).value || null; }}
			>
				<option value="">— deny login —</option>
				<option value="readonly">readonly</option>
				<option value="operator">operator</option>
				<option value="admin">admin</option>
			</select>
		</div>

		<label class="flex items-center gap-3">
			<input type="checkbox" bind:checked={oidc.auto_provision} />
			<span class="text-sm">Auto-provision unknown users on first login</span>
		</label>

		<div class="flex gap-2 pt-2">
			<Button onclick={saveOidc} disabled={oidcSavingConfig}>
				{oidcSavingConfig ? 'Saving…' : 'Save'}
			</Button>
			<Button variant="outline" onclick={loadOidc} disabled={oidcSavingConfig}>Reset</Button>
		</div>
	</div>

	<div class="mt-6 max-w-3xl rounded-lg border border-border p-5">
		<h3 class="mb-2 text-sm font-semibold">Test claim → role mapping</h3>
		<p class="mb-2 text-xs text-muted-foreground">
			Paste a sample ID-token claim payload to dry-run the role derivation
			against the saved configuration. No IdP traffic.
		</p>
		<textarea
			class="w-full rounded-md border border-border bg-background px-3 py-2 text-xs font-mono"
			rows="4"
			bind:value={oidcTestSampleClaims}
		></textarea>
		<div class="mt-2 flex items-center gap-3">
			<Button size="sm" variant="outline" onclick={testOidcMapping} disabled={oidcTesting}>
				{oidcTesting ? 'Testing…' : 'Run test'}
			</Button>
			{#if oidcTestResult}
				<span class="text-xs">{oidcTestResult}</span>
			{/if}
		</div>
	</div>
{/if}

{/if}
