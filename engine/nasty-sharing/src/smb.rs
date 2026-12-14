use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use nasty_common::{HasId, StateDir};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::info;
use uuid::Uuid;

const NASTY_SMB_CONF_PATH: &str = "/etc/samba/smb.nasty.conf";
const NASTY_SMB_SHARE_DIR: &str = "/etc/samba/nasty.d";
const STATE_DIR: &str = "/var/lib/nasty/shares/smb";
/// Engine-written Avahi service file advertising `_adisk._tcp` so Time
/// Machine shares appear in the macOS picker. Avahi auto-reloads this dir.
const NASTY_TIMEMACHINE_AVAHI_PATH: &str = "/etc/avahi/services/nasty-timemachine.service";

#[derive(Debug, Error)]
pub enum SmbError {
    #[error("share not found: {0}")]
    NotFound(String),
    #[error("share name already exists: {0}")]
    NameExists(String),
    #[error("path does not exist: {0}")]
    PathNotFound(String),
    #[error("path is not within a NASty filesystem: {0}")]
    PathNotInFilesystem(String),
    #[error("invalid share name: {0}")]
    InvalidName(String),
    #[error("a Time Machine share must be authenticated and writable (not guest, not read-only)")]
    TimeMachineRequiresAuth,
    #[error("samba reload failed: {0}")]
    ReloadFailed(String),
    #[error("principal lookup failed: {0}")]
    PrincipalLookup(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SmbShare {
    /// Unique share identifier (UUID).
    pub id: String,
    /// Samba share name used in `\\server\name` UNC paths.
    pub name: String,
    /// Absolute filesystem path being shared (must be under `/fs/`).
    pub path: String,
    /// Optional description shown in share listings.
    pub comment: Option<String>,
    /// Whether the share is read-only.
    pub read_only: bool,
    /// Whether the share is visible in network browse lists.
    pub browseable: bool,
    /// Whether unauthenticated guest access is allowed.
    pub guest_ok: bool,
    /// Usernames allowed to connect (empty means no restriction beyond authentication).
    pub valid_users: Vec<String>,
    /// Additional raw Samba parameters written to the share section.
    pub extra_params: HashMap<String, String>,
    /// Whether this share is a macOS Time Machine destination. When true the
    /// share section gets the `vfs_fruit` Time Machine options. Requires an
    /// authenticated, writable share (not guest, not read-only).
    #[serde(default)]
    pub time_machine: bool,
    /// Optional Time Machine size cap in GiB, written as
    /// `fruit:time machine max size` so macOS self-limits and thins old
    /// backups. `None` = no advertised cap (pair with a subvolume quota).
    #[serde(default)]
    pub time_machine_max_size_gib: Option<u32>,
    /// Whether the share is active in `smb.nasty.conf`.
    pub enabled: bool,
}

impl HasId for SmbShare {
    fn id(&self) -> &str {
        &self.id
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateSmbShareRequest {
    /// Samba share name (1–80 characters, no special characters).
    pub name: String,
    /// Absolute path to share (must exist and be under `/fs/`).
    pub path: String,
    /// Optional description.
    pub comment: Option<String>,
    /// Whether the share is read-only (default: false).
    pub read_only: Option<bool>,
    /// Whether the share appears in browse lists (default: true).
    pub browseable: Option<bool>,
    /// Whether guest access is allowed (default: false).
    pub guest_ok: Option<bool>,
    /// Allowed usernames; empty means no per-user restriction.
    pub valid_users: Option<Vec<String>>,
    /// Additional raw Samba parameters for this share section.
    pub extra_params: Option<HashMap<String, String>>,
    /// Make this a macOS Time Machine destination (default: false). Requires
    /// an authenticated, writable share.
    pub time_machine: Option<bool>,
    /// Optional Time Machine size cap in GiB.
    pub time_machine_max_size_gib: Option<u32>,
    /// Whether to enable the share immediately (default: true).
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateSmbShareRequest {
    /// ID of the share to update.
    pub id: String,
    /// New share name (optional; must be unique).
    pub name: Option<String>,
    /// New description (optional).
    pub comment: Option<String>,
    /// Update read-only flag (optional).
    pub read_only: Option<bool>,
    /// Update browseable flag (optional).
    pub browseable: Option<bool>,
    /// Update guest access flag (optional).
    pub guest_ok: Option<bool>,
    /// Replacement allowed-users list (optional).
    pub valid_users: Option<Vec<String>>,
    /// Replacement extra Samba parameters (optional).
    pub extra_params: Option<HashMap<String, String>>,
    /// Toggle Time Machine destination (optional).
    pub time_machine: Option<bool>,
    /// Update the Time Machine size cap in GiB (optional). Send 0 to clear.
    pub time_machine_max_size_gib: Option<u32>,
    /// Enable or disable the share (optional).
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteSmbShareRequest {
    pub id: String,
}

fn state_dir() -> StateDir {
    StateDir::new(STATE_DIR)
}

pub struct SmbService;

/// Current NSS/winbind view of a portal user's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrincipalAuthorization {
    pub principal: String,
    pub groups: Vec<String>,
}

impl Default for SmbService {
    fn default() -> Self {
        Self::new()
    }
}

impl SmbService {
    pub fn new() -> Self {
        Self
    }

    /// Ensure `/etc/samba/smb.nasty.conf` holds the current include chain,
    /// rebuilding it from the per-share configs on disk.
    ///
    /// tmpfiles creates that file *empty*, and until this branch the only
    /// writer was a share create/update/delete. A box that joins a domain
    /// before ever mutating a share therefore had no `include =
    /// /etc/samba/nasty-domain.conf` in effect, so `net ads join`/winbindd
    /// never saw the ADS globals — AD join was dead on arrival on fresh
    /// installs and stayed dead on every upgraded box until the first share
    /// mutation. Calling this at boot guarantees the chain exists before any
    /// join runs. The rebuild is idempotent and cheap (a directory scan plus
    /// one file write), so it is safe to run unconditionally on every boot.
    ///
    /// The Time Machine advertisement is refreshed too, so boxes that already
    /// have a root-only Avahi file are repaired without a share edit (#1108).
    pub async fn ensure_config_scaffolding(&self) -> Result<(), SmbError> {
        rebuild_include_list().await?;
        sync_timemachine_avahi().await;
        Ok(())
    }

    pub async fn list(&self) -> Result<Vec<SmbShare>, SmbError> {
        Ok(state_dir().load_all().await)
    }

    /// List all shares, failing instead of silently omitting unreadable state.
    pub async fn list_strict(&self) -> Result<Vec<SmbShare>, SmbError> {
        Ok(state_dir().load_all_strict().await?)
    }

    pub async fn get(&self, id: &str) -> Result<SmbShare, SmbError> {
        state_dir()
            .load::<SmbShare>(id)
            .await
            .ok_or_else(|| SmbError::NotFound(id.to_string()))
    }

    /// Resolve a local or domain principal and all of its current groups via
    /// NSS/winbind. Commands receive the principal as a single argv value;
    /// numeric GIDs are resolved separately so group names containing spaces
    /// are never split on whitespace.
    pub async fn principal_authorization(
        &self,
        principal: &str,
    ) -> Result<PrincipalAuthorization, SmbError> {
        validate_file_principal(principal)?;
        tokio::time::timeout(
            Duration::from_secs(5),
            resolve_principal_authorization(principal),
        )
        .await
        .map_err(|_| SmbError::PrincipalLookup("lookup timed out".to_string()))?
    }

    pub async fn create(&self, req: CreateSmbShareRequest) -> Result<SmbShare, SmbError> {
        validate_share_name(&req.name)?;
        validate_share_path(&req.path)?;
        if let Some(ref valid_users) = req.valid_users {
            validate_valid_users(valid_users)?;
        }

        if !Path::new(&req.path).exists() {
            return Err(SmbError::PathNotFound(req.path));
        }
        let canonical = std::fs::canonicalize(&req.path)
            .map_err(|_| SmbError::PathNotFound(req.path.clone()))?;
        if !canonical.starts_with("/fs/") {
            return Err(SmbError::PathNotInFilesystem(req.path));
        }

        let shares: Vec<SmbShare> = state_dir().load_all().await;

        if let Some(existing) = shares.into_iter().find(|s| s.name == req.name) {
            info!(
                "SMB share '{}' already exists, returning existing (idempotent)",
                req.name
            );
            return Ok(existing);
        }

        let share = SmbShare {
            id: Uuid::new_v4().to_string(),
            name: req.name,
            path: req.path,
            comment: req.comment,
            read_only: req.read_only.unwrap_or(false),
            browseable: req.browseable.unwrap_or(true),
            guest_ok: req.guest_ok.unwrap_or(false),
            valid_users: req.valid_users.unwrap_or_default(),
            extra_params: req.extra_params.unwrap_or_default(),
            time_machine: req.time_machine.unwrap_or(false),
            time_machine_max_size_gib: req.time_machine_max_size_gib.filter(|&n| n > 0),
            enabled: req.enabled.unwrap_or(true),
        };
        validate_time_machine(&share)?;

        state_dir().save(&share.id, &share).await?;
        write_share_conf(&share).await?;
        rebuild_include_list().await?;
        reload_samba().await?;
        sync_timemachine_avahi().await;
        wait_for_share_ready(&share.name).await;

        info!("Created SMB share '{}' at {}", share.name, share.path);
        Ok(share)
    }

    pub async fn update(&self, req: UpdateSmbShareRequest) -> Result<SmbShare, SmbError> {
        if let Some(ref new_name) = req.name {
            validate_share_name(new_name)?;
        }

        let mut share: SmbShare = state_dir()
            .load(&req.id)
            .await
            .ok_or_else(|| SmbError::NotFound(req.id.clone()))?;

        // Check name uniqueness if changing
        if let Some(ref new_name) = req.name {
            let shares: Vec<SmbShare> = state_dir().load_all().await;
            if shares.iter().any(|s| s.name == *new_name && s.id != req.id) {
                return Err(SmbError::NameExists(new_name.clone()));
            }
        }

        if let Some(name) = req.name {
            share.name = name;
        }
        if let Some(comment) = req.comment {
            share.comment = Some(comment);
        }
        if let Some(read_only) = req.read_only {
            share.read_only = read_only;
        }
        if let Some(browseable) = req.browseable {
            share.browseable = browseable;
        }
        if let Some(guest_ok) = req.guest_ok {
            share.guest_ok = guest_ok;
        }
        if let Some(valid_users) = req.valid_users {
            validate_valid_users(&valid_users)?;
            share.valid_users = valid_users;
        }
        if let Some(extra_params) = req.extra_params {
            share.extra_params = extra_params;
        }
        if let Some(time_machine) = req.time_machine {
            share.time_machine = time_machine;
        }
        if let Some(n) = req.time_machine_max_size_gib {
            // 0 clears the cap.
            share.time_machine_max_size_gib = if n > 0 { Some(n) } else { None };
        }
        if let Some(enabled) = req.enabled {
            share.enabled = enabled;
        }
        validate_time_machine(&share)?;

        state_dir().save(&share.id, &share).await?;
        write_share_conf(&share).await?;
        rebuild_include_list().await?;
        reload_samba().await?;
        sync_timemachine_avahi().await;

        info!("Updated SMB share '{}'", share.name);
        Ok(share)
    }

    pub async fn delete(&self, req: DeleteSmbShareRequest) -> Result<(), SmbError> {
        let _: SmbShare = state_dir()
            .load(&req.id)
            .await
            .ok_or_else(|| SmbError::NotFound(req.id.clone()))?;

        state_dir().remove(&req.id).await?;
        remove_share_conf(&req.id).await;
        rebuild_include_list().await?;
        reload_samba().await?;
        sync_timemachine_avahi().await;

        info!("Deleted SMB share '{}'", req.id);
        Ok(())
    }
}

/// Pure portal policy. Samba principal names are ASCII case-insensitive, but
/// matches remain exact so similarly named users and groups cannot collide.
pub fn share_allows_principal(share: &SmbShare, principal: &str, groups: &[String]) -> bool {
    // Raw directives are evaluated by Samba and can override path, valid
    // users, invalid users, and access semantics. The portal cannot safely
    // reproduce that effective policy, so any such share is portal-ineligible.
    if !share.enabled
        || share.guest_ok
        || share.valid_users.is_empty()
        || !share.extra_params.is_empty()
    {
        return false;
    }

    share.valid_users.iter().any(|allowed| {
        if let Some(group) = allowed.strip_prefix('@') {
            groups
                .iter()
                .any(|current| current.eq_ignore_ascii_case(group))
        } else {
            allowed.eq_ignore_ascii_case(principal)
        }
    })
}

fn validate_file_principal(principal: &str) -> Result<(), SmbError> {
    if principal.is_empty() || principal.trim() != principal || principal.starts_with('@') {
        return Err(SmbError::InvalidName(
            "file principal must be a non-empty user principal".to_string(),
        ));
    }
    validate_valid_users(&[principal.to_string()])
}

const MAX_NSS_OUTPUT: usize = 64 * 1024;
const MAX_PRINCIPAL_GROUPS: usize = 128;

struct BoundedOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

async fn resolve_principal_authorization(
    principal: &str,
) -> Result<PrincipalAuthorization, SmbError> {
    let output = run_bounded_command("id", &["-G", "--", principal]).await?;
    if !output.status.success() {
        return Err(SmbError::PrincipalLookup(format!(
            "principal does not exist: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let gids = std::str::from_utf8(&output.stdout)
        .map_err(|_| SmbError::PrincipalLookup("id returned non-UTF-8 output".to_string()))?;
    let mut unique_gids = HashSet::new();
    let gids: Vec<String> = gids
        .split_whitespace()
        .map(|gid| {
            gid.parse::<u32>()
                .map(|_| gid.to_string())
                .map_err(|_| SmbError::PrincipalLookup("id returned an invalid GID".to_string()))
        })
        .collect::<Result<_, _>>()?;
    let gids: Vec<String> = gids
        .into_iter()
        .filter(|gid| unique_gids.insert(gid.clone()))
        .collect();
    if gids.is_empty() || gids.len() > MAX_PRINCIPAL_GROUPS {
        return Err(SmbError::PrincipalLookup(
            "principal has no groups or exceeds the group limit".to_string(),
        ));
    }

    let mut groups = Vec::with_capacity(gids.len());
    for gid in gids {
        let output = run_bounded_command("getent", &["group", &gid]).await?;
        if !output.status.success() {
            return Err(SmbError::PrincipalLookup(format!(
                "could not resolve GID {gid}"
            )));
        }
        let record = std::str::from_utf8(&output.stdout).map_err(|_| {
            SmbError::PrincipalLookup("getent returned non-UTF-8 output".to_string())
        })?;
        let name = record
            .lines()
            .next()
            .and_then(|line| line.split_once(':').map(|(name, _)| name))
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                SmbError::PrincipalLookup(format!(
                    "getent returned an invalid record for GID {gid}"
                ))
            })?;
        groups.push(name.to_string());
    }

    // Local portal principals must exist in both NSS and Samba's current
    // passdb. Domain principals remain governed by the NSS/winbind lookup
    // above because they are not local passdb entries.
    if !principal.contains('\\') {
        let output = run_bounded_command("pdbedit", &["--list", "--user", principal]).await?;
        if !output.status.success() || !local_passdb_contains_principal(principal, &output.stdout) {
            return Err(SmbError::PrincipalLookup(
                "local principal is not present in Samba passdb".to_string(),
            ));
        }
    }

    Ok(PrincipalAuthorization {
        principal: principal.to_string(),
        groups,
    })
}

fn local_passdb_contains_principal(principal: &str, output: &[u8]) -> bool {
    let Ok(output) = std::str::from_utf8(output) else {
        return false;
    };
    output.lines().any(|line| {
        line.split_once(':')
            .is_some_and(|(name, _)| name.eq_ignore_ascii_case(principal))
    })
}

async fn run_bounded_command(program: &str, args: &[&str]) -> Result<BoundedOutput, SmbError> {
    use tokio::io::AsyncReadExt;

    let mut child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| SmbError::PrincipalLookup(format!("start {program}: {error}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| SmbError::PrincipalLookup(format!("capture {program} stdout")))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| SmbError::PrincipalLookup(format!("capture {program} stderr")))?;

    let collect = async {
        let read_stdout = async {
            let mut bytes = Vec::new();
            stdout
                .take((MAX_NSS_OUTPUT + 1) as u64)
                .read_to_end(&mut bytes)
                .await
                .map(|_| bytes)
        };
        let read_stderr = async {
            let mut bytes = Vec::new();
            stderr
                .take((MAX_NSS_OUTPUT + 1) as u64)
                .read_to_end(&mut bytes)
                .await
                .map(|_| bytes)
        };
        let (stdout, stderr, status) = tokio::join!(read_stdout, read_stderr, child.wait());
        let stdout = stdout.map_err(|error| {
            SmbError::PrincipalLookup(format!("read {program} stdout: {error}"))
        })?;
        let stderr = stderr.map_err(|error| {
            SmbError::PrincipalLookup(format!("read {program} stderr: {error}"))
        })?;
        let status = status
            .map_err(|error| SmbError::PrincipalLookup(format!("wait for {program}: {error}")))?;
        if stdout.len() > MAX_NSS_OUTPUT || stderr.len() > MAX_NSS_OUTPUT {
            return Err(SmbError::PrincipalLookup(format!(
                "{program} output exceeded the limit"
            )));
        }
        Ok(BoundedOutput {
            status,
            stdout,
            stderr,
        })
    };

    tokio::time::timeout(Duration::from_secs(2), collect)
        .await
        .map_err(|_| SmbError::PrincipalLookup(format!("{program} timed out")))?
}

/// Strip characters that could inject new Samba config directives.
/// Removes newlines, carriage returns, semicolons, and other control characters.
fn sanitize_smb_value(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && *c != ';' && *c != '\n' && *c != '\r')
        .collect()
}

fn validate_share_name(name: &str) -> Result<(), SmbError> {
    if name.is_empty()
        || name.len() > 80
        || name.contains([
            '/', '\\', '[', ']', ':', '|', '<', '>', '+', '=', ';', ',', '?', '*',
        ])
    {
        return Err(SmbError::InvalidName(
            "Share name must be 1-80 chars without special characters".to_string(),
        ));
    }
    Ok(())
}

/// Validate a share path before it's written into smb.conf as
/// `path = <path>`. The create/update flow also canonicalizes and
/// requires the path live under `/fs/`, so this is defense-in-depth:
/// reject characters that, if present in a real filesystem entry name,
/// would smuggle a new `include = /etc/passwd` directive into the
/// rendered share section. Newlines and carriage returns are the
/// primary concern; the rest are belt-and-braces against weird
/// filesystem entries (most are syntactically invalid in smb.conf
/// values anyway but we'd rather fail loudly than render garbage).
fn validate_share_path(path: &str) -> Result<(), SmbError> {
    if path.is_empty() {
        return Err(SmbError::InvalidName("share path is empty".to_string()));
    }
    if path
        .chars()
        .any(|c| c == '\n' || c == '\r' || c == '\0' || c == '"' || c == '#')
    {
        return Err(SmbError::InvalidName(
            "share path contains characters that would inject smb.conf directives \
             (newline, CR, NUL, double-quote, '#')"
                .to_string(),
        ));
    }
    Ok(())
}

/// Validate share `valid_users` entries. Three accepted shapes:
/// local `name`, local `@group`, and domain `DOMAIN\name` (optionally
/// `@DOMAIN\group`) — the backslash carve-out for AD member mode.
/// Everything is checked against config-injection characters the same
/// way validate_share_path is; the domain part follows NetBIOS rules
/// (≤15 chars, alphanumeric + hyphen).
fn validate_valid_users(entries: &[String]) -> Result<(), SmbError> {
    for raw in entries {
        let entry = raw.strip_prefix('@').unwrap_or(raw);
        if entry.is_empty() || entry.len() > 256 {
            return Err(SmbError::InvalidName(format!(
                "invalid valid_users entry '{raw}'"
            )));
        }
        if entry
            .chars()
            .any(|c| c.is_control() || matches!(c, ';' | '"' | '#' | '=' | '\n' | '\r'))
        {
            return Err(SmbError::InvalidName(format!(
                "valid_users entry '{raw}' contains forbidden characters"
            )));
        }
        match entry.split('\\').collect::<Vec<_>>().as_slice() {
            // Local user or group: existing character policy.
            [name] => {
                if !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                {
                    return Err(SmbError::InvalidName(format!(
                        "invalid user/group name '{raw}'"
                    )));
                }
            }
            // DOMAIN\name: NetBIOS domain + AD account (spaces/dots legal).
            [domain, name] => {
                let domain_ok = !domain.is_empty()
                    && domain.len() <= 15
                    && domain
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-');
                let name_ok = !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '));
                if !domain_ok || !name_ok {
                    return Err(SmbError::InvalidName(format!(
                        "invalid domain principal '{raw}'"
                    )));
                }
            }
            _ => {
                return Err(SmbError::InvalidName(format!(
                    "invalid valid_users entry '{raw}'"
                )));
            }
        }
    }
    Ok(())
}

/// Render a single share config section. Pure: no I/O.
fn render_share_conf(share: &SmbShare) -> String {
    let mut conf = format!("[{}]\n", sanitize_smb_value(&share.name));
    conf.push_str(&format!("    path = {}\n", share.path));

    if let Some(ref comment) = share.comment {
        conf.push_str(&format!("    comment = {}\n", sanitize_smb_value(comment)));
    }

    conf.push_str(&format!(
        "    read only = {}\n",
        if share.read_only { "yes" } else { "no" }
    ));
    conf.push_str(&format!(
        "    browseable = {}\n",
        if share.browseable { "yes" } else { "no" }
    ));
    conf.push_str(&format!(
        "    guest ok = {}\n",
        if share.guest_ok { "yes" } else { "no" }
    ));

    if share.guest_ok {
        conf.push_str("    force user = nobody\n");
        conf.push_str("    force group = nogroup\n");
        conf.push_str("    create mask = 0666\n");
        conf.push_str("    directory mask = 0777\n");
    } else if !share.valid_users.is_empty() {
        // Authenticated share: force operations as the first valid user
        // so writes use that identity regardless of the connecting user.
        // Skip @group entries — they're not user accounts.
        if let Some(first_user) = share.valid_users.iter().find(|u| !u.starts_with('@')) {
            conf.push_str(&format!(
                "    force user = {}\n",
                sanitize_smb_value(first_user)
            ));
        }
        conf.push_str("    create mask = 0664\n");
        conf.push_str("    directory mask = 0775\n");
    }

    if !share.valid_users.is_empty() {
        // smb.conf list parameters split on whitespace, so an unquoted
        // entry containing a space (e.g. an AD group like `CORP\domain
        // admins`) would be parsed as two separate tokens. Quote any
        // entry with a space to preserve its boundary. This is safe from
        // quote-injection because validate_valid_users already rejects
        // '"' in entries at the API boundary, and sanitize_smb_value
        // doesn't strip '"' — so a validated entry can't smuggle its own
        // closing quote.
        let sanitized_users: Vec<String> = share
            .valid_users
            .iter()
            .map(|u| {
                let s = sanitize_smb_value(u);
                if s.contains(' ') {
                    format!("\"{s}\"")
                } else {
                    s
                }
            })
            .collect();
        conf.push_str(&format!(
            "    valid users = {}\n",
            sanitized_users.join(" ")
        ));
    }

    let mut extra: Vec<_> = share.extra_params.iter().collect();
    extra.sort_by_key(|(k, _)| *k);
    for (key, value) in extra {
        conf.push_str(&format!(
            "    {} = {}\n",
            sanitize_smb_value(key),
            sanitize_smb_value(value)
        ));
    }

    // Time Machine block last so it can't be silently overridden by an
    // extra_params entry. The recommended vfs_fruit options for a macOS
    // Time Machine destination over SMB (streams_xattr is backed by bcachefs
    // xattrs).
    if share.time_machine {
        conf.push_str("    vfs objects = catia fruit streams_xattr\n");
        conf.push_str("    fruit:time machine = yes\n");
        conf.push_str("    fruit:metadata = stream\n");
        conf.push_str("    fruit:posix_rename = yes\n");
        conf.push_str("    fruit:veto_appledouble = no\n");
        conf.push_str("    fruit:wipe_intentionally_left_blank_rfork = yes\n");
        conf.push_str("    fruit:delete_empty_adfiles = yes\n");
        if let Some(gib) = share.time_machine_max_size_gib {
            conf.push_str(&format!("    fruit:time machine max size = {gib}G\n"));
        }
    }

    conf
}

/// A Time Machine share must be authenticated and writable — guest access or
/// read-only would make it unusable as a backup target.
fn validate_time_machine(share: &SmbShare) -> Result<(), SmbError> {
    if share.time_machine && (share.guest_ok || share.read_only) {
        return Err(SmbError::TimeMachineRequiresAuth);
    }
    Ok(())
}

/// Write a single share config file: /etc/samba/nasty.d/{id}.conf
async fn write_share_conf(share: &SmbShare) -> Result<(), SmbError> {
    tokio::fs::create_dir_all(NASTY_SMB_SHARE_DIR).await?;

    let path = share_conf_path(&share.id);

    if !share.enabled {
        let _ = tokio::fs::remove_file(&path).await;
        return Ok(());
    }

    let conf = render_share_conf(share);
    tokio::fs::write(&path, &conf).await?;

    // Make the directory writable by any authenticated user.
    // Samba handles access control through its own authentication layer
    // (valid_users, guest ok, etc.) — filesystem permissions should be permissive.
    // Using chown with usernames fails when the user only exists in Samba's
    // database (pdbedit) but not as a UNIX system user.
    nasty_common::cmd::try_run("chmod", &["0777", &share.path]).await;

    Ok(())
}

/// Remove the config file for a share.
async fn remove_share_conf(id: &str) {
    let path = share_conf_path(id);
    if let Err(e) = tokio::fs::remove_file(&path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("Failed to remove share conf {path}: {e}");
    }
}

/// Rebuild smb.nasty.conf as a list of includes from per-share files.
/// Also includes the engine-managed tuning config — this must be an `include`
/// directive here rather than a `config file` in smb.conf, because Samba's
/// `config file` replaces the entire config and prevents subsequent directives
/// (like share includes) from being processed.
async fn rebuild_include_list() -> Result<(), SmbError> {
    tokio::fs::create_dir_all(NASTY_SMB_SHARE_DIR).await?;

    let mut share_conf_names = Vec::new();
    let mut dir = tokio::fs::read_dir(NASTY_SMB_SHARE_DIR).await?;
    while let Ok(Some(entry)) = dir.next_entry().await {
        let name = entry.file_name();
        let name = name.to_string_lossy().into_owned();
        if name.ends_with(".conf") {
            share_conf_names.push(name);
        }
    }

    let includes = render_include_list(&share_conf_names);
    tokio::fs::write(NASTY_SMB_CONF_PATH, &includes).await?;
    Ok(())
}

/// Build the contents of `smb.nasty.conf`: header comment, engine-managed
/// global includes (domain, tuning), then one `include =` line per per-share
/// config file name. Pure so it's testable without a filesystem.
fn render_include_list(share_conf_names: &[String]) -> String {
    let mut includes = String::from("# Managed by NASty — do not edit manually\n");
    includes.push_str("# Per-share configs in /etc/samba/nasty.d/\n\n");

    // Domain (AD member) global parameters. The file exists on every box
    // (tmpfiles) and is empty until a join renders the ADS block into it,
    // so unjoined boxes get byte-identical effective config.
    includes.push_str("include = /etc/samba/nasty-domain.conf\n\n");

    // Include engine-managed performance tuning (thread counts, timeouts, etc)
    includes.push_str("include = /etc/samba/nasty-tuning.conf\n\n");

    for name in share_conf_names {
        includes.push_str(&format!("include = {NASTY_SMB_SHARE_DIR}/{name}\n"));
    }

    includes
}

/// Path to the per-share SMB config file.
fn share_conf_path(id: &str) -> String {
    format!("{NASTY_SMB_SHARE_DIR}/{id}.conf")
}

/// Build the `_adisk._tcp` Avahi service-group XML for the given Time Machine
/// share names, or `None` when there are none (caller removes the file).
///
/// Each share becomes a `dkN=adVN=<name>,adVF=0x82` TXT record — that's how
/// macOS Time Machine discovers selectable destinations; `adVF=0x82` flags
/// the disk as Time Machine capable. The companion `sys=…adVF=0x100` record
/// advertises the host's overall Time Machine support.
fn build_timemachine_avahi_xml(tm_share_names: &[String]) -> Option<String> {
    if tm_share_names.is_empty() {
        return None;
    }
    let mut dk = String::new();
    for (i, name) in tm_share_names.iter().enumerate() {
        // Share names are already validated to a safe character set, but
        // escape XML metacharacters defensively.
        let safe = xml_escape(name);
        dk.push_str(&format!(
            "    <txt-record>dk{i}=adVN={safe},adVF=0x82</txt-record>\n"
        ));
    }
    Some(format!(
        "<?xml version=\"1.0\" standalone='no'?>\n\
         <!DOCTYPE service-group SYSTEM \"avahi-service.dtd\">\n\
         <!-- Managed by NASty — do not edit manually -->\n\
         <service-group>\n\
         \x20 <name replace-wildcards=\"yes\">%h</name>\n\
         \x20 <service>\n\
         \x20\x20\x20 <type>_adisk._tcp</type>\n\
         \x20\x20\x20 <port>9</port>\n\
         \x20\x20\x20 <txt-record>sys=waMa=0,adVF=0x100</txt-record>\n\
         {dk}\
         \x20 </service>\n\
         </service-group>\n"
    ))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// avahi-daemon reads its service files unprivileged, but the engine's
/// `UMask=0077` would leave them root-only.
async fn write_world_readable(path: impl AsRef<Path>, contents: &str) -> std::io::Result<()> {
    tokio::fs::write(&path, contents).await?;
    tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).await
}

/// Recompute the `_adisk` advertisement from current state: write the Avahi
/// service file listing every enabled Time Machine share, or remove it when
/// there are none. Best-effort — discovery is a convenience, not correctness,
/// so failures are logged, not propagated.
async fn sync_timemachine_avahi() {
    let shares: Vec<SmbShare> = state_dir().load_all().await;
    let names: Vec<String> = shares
        .into_iter()
        .filter(|s| s.enabled && s.time_machine)
        .map(|s| s.name)
        .collect();

    match build_timemachine_avahi_xml(&names) {
        Some(xml) => {
            if let Some(parent) = Path::new(NASTY_TIMEMACHINE_AVAHI_PATH).parent()
                && let Err(e) = tokio::fs::create_dir_all(parent).await
            {
                tracing::warn!("Time Machine: could not ensure {}: {e}", parent.display());
                return;
            }
            if let Err(e) = write_world_readable(NASTY_TIMEMACHINE_AVAHI_PATH, &xml).await {
                tracing::warn!("Time Machine: could not write Avahi service file: {e}");
                return;
            }
        }
        None => {
            if let Err(e) = tokio::fs::remove_file(NASTY_TIMEMACHINE_AVAHI_PATH).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!("Time Machine: could not remove Avahi service file: {e}");
            }
        }
    }

    // Avahi auto-reloads /etc/avahi/services via inotify; nudge it as a
    // best-effort fallback (no-op if avahi isn't running).
    let _ = tokio::process::Command::new("systemctl")
        .args(["reload", "avahi-daemon"])
        .output()
        .await;
}

/// Wait for an SMB share to be visible after smbcontrol reload.
/// Uses `testparm` to verify the share is in the loaded config — this works
/// for all shares regardless of authentication settings (unlike smbclient -L
/// which requires guest access to list shares).
async fn wait_for_share_ready(share_name: &str) {
    for attempt in 1..=10 {
        let output = tokio::process::Command::new("testparm")
            .args(["-s", "--section-name", share_name])
            .stderr(std::process::Stdio::null())
            .output()
            .await;
        if let Ok(out) = output {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if stdout.contains(share_name) {
                info!("SMB share '{share_name}' is ready (attempt {attempt})");
                return;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    tracing::warn!("SMB share '{share_name}' readiness check timed out — proceeding anyway");
}

async fn reload_samba() -> Result<(), SmbError> {
    let output = tokio::process::Command::new("smbcontrol")
        .args(["all", "reload-config"])
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SmbError::ReloadFailed(stderr.to_string()));
    }

    info!("Samba configuration reloaded");
    Ok(())
}

// ── SMB User Management ─────────────────────────────────────────

const SMB_USER_UID_MIN: u32 = 3000;

/// SMB user info returned by list.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SmbUser {
    /// Linux username.
    pub username: String,
    /// Unix UID.
    pub uid: u32,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateSmbUserRequest {
    /// Username (alphanumeric + hyphens, 1-32 chars).
    pub username: String,
    /// Password for SMB authentication.
    pub password: String,
}

impl SmbService {
    /// Create a Linux system user and set their Samba password.
    pub async fn create_user(&self, req: CreateSmbUserRequest) -> Result<SmbUser, SmbError> {
        let username = req.username.trim();
        check_identity_name(username, "username")?;

        // Check if user already exists
        let check = tokio::process::Command::new("id")
            .arg(username)
            .output()
            .await
            .map_err(|e| SmbError::ReloadFailed(format!("id: {e}")))?;
        if check.status.success() {
            return Err(SmbError::NameExists(username.to_string()));
        }

        // Find next available UID
        let uid = next_available_uid().await;

        // Create system user with no shell, no home
        let output = tokio::process::Command::new("useradd")
            .args([
                "--system",
                "--uid",
                &uid.to_string(),
                "--no-create-home",
                "--shell",
                "/usr/sbin/nologin",
                username,
            ])
            .output()
            .await
            .map_err(|e| SmbError::ReloadFailed(format!("useradd: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(SmbError::ReloadFailed(format!("useradd failed: {stderr}")));
        }

        // Set Samba password
        set_smb_password(username, &req.password).await?;

        info!("Created SMB user '{username}' (UID {uid})");
        Ok(SmbUser {
            username: username.to_string(),
            uid,
        })
    }

    /// Delete a Linux system user and remove their Samba password.
    pub async fn delete_user(&self, username: &str) -> Result<(), SmbError> {
        require_managed(IdentityDb::User, username).await?;
        // Remove Samba password. `try_run` logs failures so a stale
        // pdbedit entry that survives a "delete user" is debuggable.
        nasty_common::cmd::try_run("smbpasswd", &["-x", username]).await;

        // Delete system user
        let output = tokio::process::Command::new("userdel")
            .arg(username)
            .output()
            .await
            .map_err(|e| SmbError::ReloadFailed(format!("userdel: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(SmbError::ReloadFailed(format!("userdel failed: {stderr}")));
        }

        info!("Deleted SMB user '{username}'");
        Ok(())
    }

    /// Change an SMB user's password.
    pub async fn set_user_password(&self, username: &str, password: &str) -> Result<(), SmbError> {
        require_managed(IdentityDb::User, username).await?;
        set_smb_password(username, password).await?;
        info!("Changed password for SMB user '{username}'");
        Ok(())
    }

    /// List SMB users (system users with UID >= SMB_USER_UID_MIN and in Samba's database).
    pub async fn list_users(&self) -> Result<Vec<SmbUser>, SmbError> {
        // List users from smbpasswd database
        let output = tokio::process::Command::new("pdbedit")
            .args(["-L", "-d", "0"])
            .output()
            .await
            .map_err(|e| SmbError::ReloadFailed(format!("pdbedit: {e}")))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut users = Vec::new();
        for line in stdout.lines() {
            // pdbedit -L format: "username:uid:full name"
            let parts: Vec<&str> = line.splitn(3, ':').collect();
            if parts.len() >= 2
                && let Ok(uid) = parts[1].parse::<u32>()
                && MANAGED_ID_RANGE.contains(&uid)
            {
                users.push(SmbUser {
                    username: parts[0].to_string(),
                    uid,
                });
            }
        }
        Ok(users)
    }
}

// ── SMB Group Management ────────────────────────────────────────

const SMB_GROUP_GID_MIN: u32 = 3000;

/// SMB group info returned by list.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SmbGroup {
    /// Linux group name.
    pub name: String,
    /// Unix GID.
    pub gid: u32,
    /// Group members (usernames).
    pub members: Vec<String>,
}

impl SmbService {
    /// Create a Linux system group for SMB access control.
    pub async fn create_group(&self, name: &str) -> Result<SmbGroup, SmbError> {
        let name = name.trim();
        check_identity_name(name, "group name")?;

        // Check if group already exists
        let check = tokio::process::Command::new("getent")
            .args(["group", name])
            .output()
            .await
            .map_err(|e| SmbError::ReloadFailed(format!("getent: {e}")))?;
        if check.status.success() {
            return Err(SmbError::NameExists(name.to_string()));
        }

        let gid = next_available_gid().await;

        let output = tokio::process::Command::new("groupadd")
            .args(["--gid", &gid.to_string(), name])
            .output()
            .await
            .map_err(|e| SmbError::ReloadFailed(format!("groupadd: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(SmbError::ReloadFailed(format!("groupadd failed: {stderr}")));
        }

        info!("Created SMB group '{name}' (GID {gid})");
        Ok(SmbGroup {
            name: name.to_string(),
            gid,
            members: vec![],
        })
    }

    /// Delete a Linux system group.
    pub async fn delete_group(&self, name: &str) -> Result<(), SmbError> {
        require_managed(IdentityDb::Group, name).await?;
        let output = tokio::process::Command::new("groupdel")
            .arg(name)
            .output()
            .await
            .map_err(|e| SmbError::ReloadFailed(format!("groupdel: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(SmbError::ReloadFailed(format!("groupdel failed: {stderr}")));
        }
        info!("Deleted SMB group '{name}'");
        Ok(())
    }

    /// List SMB-managed groups (GIDs in the 3000+ range).
    pub async fn list_groups(&self) -> Result<Vec<SmbGroup>, SmbError> {
        let content = tokio::fs::read_to_string("/etc/group")
            .await
            .map_err(|e| SmbError::ReloadFailed(format!("read /etc/group: {e}")))?;

        let mut groups = Vec::new();
        for line in content.lines() {
            // /etc/group format: name:x:gid:member1,member2
            let parts: Vec<&str> = line.splitn(4, ':').collect();
            if parts.len() >= 3
                && let Ok(gid) = parts[2].parse::<u32>()
                && (SMB_GROUP_GID_MIN..SMB_GROUP_GID_MIN + 1000).contains(&gid)
            {
                let members = parts
                    .get(3)
                    .map(|m| {
                        m.split(',')
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                groups.push(SmbGroup {
                    name: parts[0].to_string(),
                    gid,
                    members,
                });
            }
        }
        Ok(groups)
    }

    /// Add a user to a group.
    pub async fn add_group_member(&self, group: &str, user: &str) -> Result<(), SmbError> {
        require_managed(IdentityDb::Group, group).await?;
        require_managed(IdentityDb::User, user).await?;
        let output = tokio::process::Command::new("usermod")
            .args(["-aG", group, user])
            .output()
            .await
            .map_err(|e| SmbError::ReloadFailed(format!("usermod: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(SmbError::ReloadFailed(format!("usermod failed: {stderr}")));
        }
        info!("Added user '{user}' to group '{group}'");
        Ok(())
    }

    /// Remove a user from a group.
    pub async fn remove_group_member(&self, group: &str, user: &str) -> Result<(), SmbError> {
        require_managed(IdentityDb::Group, group).await?;
        require_managed(IdentityDb::User, user).await?;
        let output = tokio::process::Command::new("gpasswd")
            .args(["-d", user, group])
            .output()
            .await
            .map_err(|e| SmbError::ReloadFailed(format!("gpasswd: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(SmbError::ReloadFailed(format!("gpasswd failed: {stderr}")));
        }
        info!("Removed user '{user}' from group '{group}'");
        Ok(())
    }
}

// ── Managed identity guard ──────────────────────────────────────
//
// The SMB identity RPCs run useradd/userdel/usermod/gpasswd/smbpasswd as
// root. They may only touch accounts and groups NASty created: those in the
// range the allocators hand out. Anything else (root, admin, wheel, docker,
// nixbld*) is a host identity and out of reach (GHSA-cqjp-xfmm-647j).

const MANAGED_ID_RANGE: std::ops::Range<u32> = 3000..4000;

/// Name rules for SMB users and groups. A leading `-` would be read as an
/// option by the account tools.
fn check_identity_name(name: &str, what: &str) -> Result<(), SmbError> {
    if name.is_empty() || name.len() > 32 {
        return Err(SmbError::InvalidName(format!(
            "{what} must be 1-32 characters"
        )));
    }
    if name.starts_with('-')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(SmbError::InvalidName(format!(
            "{what} must be alphanumeric, hyphens, or underscores, and not start with a hyphen"
        )));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum IdentityDb {
    User,
    Group,
}

/// The id of `name` from a `getent passwd|group` line, if the line is for
/// exactly that name (getent also resolves numeric ids).
fn getent_id(line: &str, name: &str) -> Option<u32> {
    let mut fields = line.split(':');
    (fields.next()? == name).then_some(())?;
    fields.nth(1)?.parse().ok()
}

fn check_managed_id(db: IdentityDb, name: &str, id: Option<u32>) -> Result<(), SmbError> {
    let what = match db {
        IdentityDb::User => "user",
        IdentityDb::Group => "group",
    };
    match id {
        Some(id) if MANAGED_ID_RANGE.contains(&id) => Ok(()),
        Some(_) => Err(SmbError::InvalidName(format!(
            "{what} '{name}' is not an SMB {what} managed by NASty"
        ))),
        None => Err(SmbError::InvalidName(format!(
            "{what} '{name}' does not exist"
        ))),
    }
}

async fn require_managed(db: IdentityDb, name: &str) -> Result<(), SmbError> {
    check_identity_name(name, "name")?;
    let database = match db {
        IdentityDb::User => "passwd",
        IdentityDb::Group => "group",
    };
    let output = tokio::process::Command::new("getent")
        .args([database, name])
        .output()
        .await
        .map_err(|e| SmbError::ReloadFailed(format!("getent: {e}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let id = stdout.lines().find_map(|line| getent_id(line, name));
    check_managed_id(db, name, id)
}

/// Find the next available GID starting from SMB_GROUP_GID_MIN.
async fn next_available_gid() -> u32 {
    for gid in SMB_GROUP_GID_MIN..SMB_GROUP_GID_MIN + 1000 {
        let check = tokio::process::Command::new("getent")
            .args(["group", &gid.to_string()])
            .output()
            .await;
        if let Ok(out) = check
            && !out.status.success()
        {
            return gid;
        }
    }
    SMB_GROUP_GID_MIN
}

/// Set Samba password for a user via smbpasswd stdin.
async fn set_smb_password(username: &str, password: &str) -> Result<(), SmbError> {
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new("smbpasswd")
        .args(["-a", "-s", username])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| SmbError::ReloadFailed(format!("smbpasswd: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        // smbpasswd -s reads password twice from stdin
        let input = format!("{password}\n{password}\n");
        stdin
            .write_all(input.as_bytes())
            .await
            .map_err(|e| SmbError::ReloadFailed(format!("smbpasswd stdin: {e}")))?;
    }

    let output = child
        .wait_with_output()
        .await
        .map_err(|e| SmbError::ReloadFailed(format!("smbpasswd wait: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SmbError::ReloadFailed(format!(
            "smbpasswd failed: {stderr}"
        )));
    }
    Ok(())
}

/// Find the next available UID starting from SMB_USER_UID_MIN.
async fn next_available_uid() -> u32 {
    for uid in SMB_USER_UID_MIN..SMB_USER_UID_MIN + 1000 {
        let check = tokio::process::Command::new("id")
            .arg(uid.to_string())
            .output()
            .await;
        if let Ok(out) = check
            && !out.status.success()
        {
            return uid;
        }
    }
    SMB_USER_UID_MIN // fallback
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_share() -> SmbShare {
        SmbShare {
            id: "id-1".to_string(),
            name: "share1".to_string(),
            path: "/fs/p/data".to_string(),
            comment: None,
            read_only: false,
            browseable: true,
            guest_ok: false,
            valid_users: vec![],
            extra_params: HashMap::new(),
            time_machine: false,
            time_machine_max_size_gib: None,
            enabled: true,
        }
    }

    // ── validators / sanitizers ────────────────────────────────────

    #[test]
    fn sanitize_smb_value_strips_injection_chars() {
        assert_eq!(sanitize_smb_value("hello"), "hello");
        assert_eq!(sanitize_smb_value("a;b\nc\rd"), "abcd");
        assert_eq!(
            sanitize_smb_value("name\twith\x01control"),
            "namewithcontrol"
        );
    }

    #[test]
    fn validate_share_name_accepts_normal_names() {
        assert!(validate_share_name("docs").is_ok());
        assert!(validate_share_name("My Share 2024").is_ok());
    }

    #[test]
    fn validate_share_name_rejects_invalid() {
        assert!(validate_share_name("").is_err());
        assert!(validate_share_name(&"x".repeat(81)).is_err());
        for bad in ["a/b", "a\\b", "a[b", "a]b", "a:b", "a|b", "a;b"] {
            assert!(validate_share_name(bad).is_err(), "should reject '{bad}'");
        }
    }

    #[test]
    fn validate_share_path_accepts_real_paths() {
        assert!(validate_share_path("/fs/tank/docs").is_ok());
        assert!(validate_share_path("/fs/pool/My Files").is_ok());
        assert!(validate_share_path("/fs/a/b/c-d_e.f").is_ok());
    }

    #[test]
    fn validate_share_path_rejects_smb_conf_injection() {
        // Newline + new key=value smuggles a fresh smb.conf directive
        // into the rendered share section, e.g. an extra `include = `.
        assert!(validate_share_path("/fs/tank\ninclude = /etc/passwd").is_err());
        assert!(validate_share_path("/fs/tank\rinclude").is_err());
        assert!(validate_share_path("/fs/tank\0bad").is_err());
        // `#` starts a comment in smb.conf — a path containing it
        // would silently truncate the path line on parse.
        assert!(validate_share_path("/fs/tank#comment").is_err());
        // Double-quote could break a quoted value if the renderer
        // later switches to quoted style.
        assert!(validate_share_path("/fs/tank\"quoted").is_err());
    }

    #[test]
    fn validate_share_path_rejects_empty() {
        assert!(validate_share_path("").is_err());
    }

    #[test]
    fn validate_valid_users_accepts_local_group_and_domain_forms() {
        assert!(validate_valid_users(&["alice".into()]).is_ok());
        assert!(validate_valid_users(&["@staff".into()]).is_ok());
        assert!(validate_valid_users(&["CORP\\alice".into()]).is_ok());
        assert!(validate_valid_users(&["@CORP\\domain admins".into()]).is_ok());
        // AD account names may contain dots and spaces.
        assert!(validate_valid_users(&["CORP\\svc account.backup".into()]).is_ok());
    }

    #[test]
    fn validate_valid_users_rejects_injection_shapes() {
        // Same smuggling shapes validate_share_path pins (newline/config
        // injection), plus structural garbage.
        assert!(validate_valid_users(&["alice\ninclude = /etc/passwd".into()]).is_err());
        assert!(validate_valid_users(&["alice;rm".into()]).is_err());
        assert!(
            validate_valid_users(&["CORP\\\\alice".into()]).is_err(),
            "double backslash"
        );
        assert!(
            validate_valid_users(&["\\alice".into()]).is_err(),
            "empty domain part"
        );
        assert!(
            validate_valid_users(&["CORP\\".into()]).is_err(),
            "empty account part"
        );
        assert!(validate_valid_users(&["".into()]).is_err());
        assert!(validate_valid_users(&["THISNETBIOSNAMEISTOOLONG\\alice".into()]).is_err());
    }

    #[test]
    fn portal_share_policy_matches_direct_users_exactly_and_case_insensitively() {
        let mut share = minimal_share();
        share.valid_users = vec!["CORP\\Alice".into()];

        assert!(share_allows_principal(&share, "corp\\alice", &[]));
        assert!(!share_allows_principal(&share, "CORP\\alice2", &[]));
        assert!(!share_allows_principal(&share, "alice", &[]));
    }

    #[test]
    fn portal_share_policy_matches_local_and_domain_groups_with_spaces() {
        let mut share = minimal_share();
        share.valid_users = vec!["@staff".into(), "@CORP\\Domain Users".into()];

        assert!(share_allows_principal(&share, "alice", &["STAFF".into()]));
        assert!(share_allows_principal(
            &share,
            "CORP\\alice",
            &["corp\\domain users".into()]
        ));
        assert!(!share_allows_principal(
            &share,
            "CORP\\alice",
            &["CORP\\Domain User".into()]
        ));
    }

    #[test]
    fn portal_share_policy_denies_disabled_guest_and_unrestricted_shares() {
        let mut share = minimal_share();
        share.valid_users = vec!["alice".into()];

        share.enabled = false;
        assert!(!share_allows_principal(&share, "alice", &[]));
        share.enabled = true;
        share.guest_ok = true;
        assert!(!share_allows_principal(&share, "alice", &[]));
        share.guest_ok = false;
        share.valid_users.clear();
        assert!(!share_allows_principal(&share, "alice", &[]));
    }

    #[test]
    fn identity_mutations_only_reach_nasty_managed_ids() {
        // Host identities: root, the admin login, sudo/docker groups, nix builders.
        for (line, name) in [
            ("root:x:0:0:root:/root:/bin/sh", "root"),
            ("admin:x:1000:100::/home/admin:/bin/sh", "admin"),
            ("wheel:x:1:admin", "wheel"),
            ("docker:x:131:", "docker"),
            ("nixbld1:x:30001:30000::/var/empty:/bin/nologin", "nixbld1"),
        ] {
            let id = getent_id(line, name);
            assert!(id.is_some(), "{line}");
            assert!(
                check_managed_id(IdentityDb::User, name, id).is_err(),
                "{name}"
            );
        }
        let id = getent_id("alice:x:3001:3001::/var/empty:/bin/nologin", "alice");
        assert!(check_managed_id(IdentityDb::User, "alice", id).is_ok());
        let id = getent_id("family:x:3002:alice,bob", "family");
        assert!(check_managed_id(IdentityDb::Group, "family", id).is_ok());
        // `getent passwd 0` answers with root's line: not the name asked for.
        assert_eq!(getent_id("root:x:0:0:root:/root:/bin/sh", "0"), None);
        assert!(check_managed_id(IdentityDb::Group, "gone", None).is_err());
    }

    #[test]
    fn identity_names_cannot_be_options() {
        assert!(check_identity_name("alice_2", "name").is_ok());
        for bad in ["", "-r", "--help", "a b", "a:b", &"x".repeat(33)] {
            assert!(check_identity_name(bad, "name").is_err(), "{bad}");
        }
    }

    #[test]
    fn portal_share_policy_denies_all_raw_samba_parameters() {
        let mut share = minimal_share();
        share.valid_users = vec!["alice".into()];

        for key in ["valid users", "invalid users", "path", "read only"] {
            share.extra_params.clear();
            share.extra_params.insert(key.into(), "override".into());
            assert!(!share_allows_principal(&share, "alice", &[]));
        }
    }

    #[test]
    fn local_passdb_membership_requires_an_exact_principal_record() {
        assert!(local_passdb_contains_principal(
            "alice",
            b"alice:1001:Alice Example\n"
        ));
        assert!(local_passdb_contains_principal(
            "ALICE",
            b"alice:1001:Alice Example\n"
        ));
        assert!(!local_passdb_contains_principal(
            "alice",
            b"alice2:1002:Alice Two\n"
        ));
        assert!(!local_passdb_contains_principal("alice", b"not-a-record\n"));
        assert!(!local_passdb_contains_principal(
            "alice",
            b"bad\xffrecord\n"
        ));
    }

    #[test]
    fn file_principal_validation_accepts_users_but_not_groups_or_whitespace() {
        assert!(validate_file_principal("alice").is_ok());
        assert!(validate_file_principal("CORP\\Alice Smith").is_ok());
        assert!(validate_file_principal("@staff").is_err());
        assert!(validate_file_principal(" alice").is_err());
        assert!(validate_file_principal("").is_err());
    }

    // ── render_share_conf ──────────────────────────────────────────

    #[test]
    fn render_share_conf_minimal() {
        let out = render_share_conf(&minimal_share());
        assert_eq!(
            out,
            "[share1]\n    \
             path = /fs/p/data\n    \
             read only = no\n    \
             browseable = yes\n    \
             guest ok = no\n"
        );
    }

    #[test]
    fn render_share_conf_with_comment() {
        let mut share = minimal_share();
        share.comment = Some("Family photos".to_string());
        let out = render_share_conf(&share);
        assert!(out.contains("    comment = Family photos\n"));
    }

    #[test]
    fn render_share_conf_guest_ok_emits_nobody_block() {
        let mut share = minimal_share();
        share.guest_ok = true;
        let out = render_share_conf(&share);
        assert!(out.contains("    guest ok = yes\n"));
        assert!(out.contains("    force user = nobody\n"));
        assert!(out.contains("    force group = nogroup\n"));
        assert!(out.contains("    create mask = 0666\n"));
        assert!(out.contains("    directory mask = 0777\n"));
    }

    #[test]
    fn render_share_conf_authenticated_force_user_picks_first_non_group() {
        let mut share = minimal_share();
        share.valid_users = vec![
            "@admins".to_string(),
            "alice".to_string(),
            "bob".to_string(),
        ];
        let out = render_share_conf(&share);
        assert!(out.contains("    force user = alice\n"));
        assert!(out.contains("    valid users = @admins alice bob\n"));
        assert!(out.contains("    create mask = 0664\n"));
        assert!(out.contains("    directory mask = 0775\n"));
    }

    #[test]
    fn render_share_conf_authenticated_all_groups_omits_force_user() {
        let mut share = minimal_share();
        share.valid_users = vec!["@admins".to_string(), "@users".to_string()];
        let out = render_share_conf(&share);
        assert!(!out.contains("force user"));
        assert!(out.contains("    valid users = @admins @users\n"));
    }

    #[test]
    fn render_share_conf_quotes_spaced_valid_users_entries() {
        // AD group names commonly contain spaces (`CORP\domain admins`).
        // Unquoted, Samba splits the space-joined `valid users` list into
        // two tokens — a broken group ref plus a bare `admins` that can
        // match an unintended account. Quoting preserves entry boundaries.
        let mut share = minimal_share();
        share.valid_users = vec!["@CORP\\domain admins".to_string(), "alice".to_string()];
        let conf = render_share_conf(&share);
        assert!(
            conf.contains("valid users = \"@CORP\\domain admins\" alice"),
            "{conf}"
        );
    }

    #[test]
    fn render_share_conf_extra_params_sorted_and_sanitized() {
        let mut share = minimal_share();
        share
            .extra_params
            .insert("zeta".to_string(), "1".to_string());
        share
            .extra_params
            .insert("alpha".to_string(), "two".to_string());
        share
            .extra_params
            .insert("middle".to_string(), "v;injected\nx".to_string());
        let out = render_share_conf(&share);
        // Sorted by key: alpha, middle, zeta.
        let alpha_pos = out.find("alpha = two").unwrap();
        let middle_pos = out.find("middle = ").unwrap();
        let zeta_pos = out.find("zeta = 1").unwrap();
        assert!(alpha_pos < middle_pos && middle_pos < zeta_pos);
        // Injection chars in the value got stripped.
        assert!(out.contains("    middle = vinjectedx\n"));
    }

    // ── render_include_list ──────────────────────────────────────────

    #[test]
    fn include_list_puts_domain_conf_first() {
        let rendered = render_include_list(&["abc.conf".to_string()]);
        let domain_pos = rendered
            .find("include = /etc/samba/nasty-domain.conf")
            .expect("domain include present");
        let tuning_pos = rendered
            .find("include = /etc/samba/nasty-tuning.conf")
            .unwrap();
        let share_pos = rendered
            .find("include = /etc/samba/nasty.d/abc.conf")
            .unwrap();
        // Global-scope ADS params must land before any share section opens.
        assert!(
            domain_pos < tuning_pos && tuning_pos < share_pos,
            "{rendered}"
        );
    }

    // ── Time Machine ───────────────────────────────────────────────────

    #[test]
    fn render_share_conf_time_machine_emits_fruit_block() {
        let mut share = minimal_share();
        share.valid_users = vec!["alice".to_string()];
        share.time_machine = true;
        let out = render_share_conf(&share);
        assert!(out.contains("    vfs objects = catia fruit streams_xattr\n"));
        assert!(out.contains("    fruit:time machine = yes\n"));
        assert!(out.contains("    fruit:metadata = stream\n"));
        // No cap unless one is set.
        assert!(!out.contains("fruit:time machine max size"));
    }

    #[test]
    fn render_share_conf_time_machine_max_size() {
        let mut share = minimal_share();
        share.valid_users = vec!["alice".to_string()];
        share.time_machine = true;
        share.time_machine_max_size_gib = Some(500);
        let out = render_share_conf(&share);
        assert!(out.contains("    fruit:time machine max size = 500G\n"));
    }

    #[test]
    fn render_share_conf_without_time_machine_emits_no_fruit() {
        let out = render_share_conf(&minimal_share());
        assert!(!out.contains("fruit:"));
        assert!(!out.contains("vfs objects"));
    }

    #[test]
    fn validate_time_machine_rejects_guest_and_readonly() {
        let mut share = minimal_share();
        share.time_machine = true;
        share.valid_users = vec!["alice".to_string()];
        assert!(validate_time_machine(&share).is_ok());

        let mut guest = share.clone();
        guest.guest_ok = true;
        assert!(matches!(
            validate_time_machine(&guest),
            Err(SmbError::TimeMachineRequiresAuth)
        ));

        let mut ro = share.clone();
        ro.read_only = true;
        assert!(matches!(
            validate_time_machine(&ro),
            Err(SmbError::TimeMachineRequiresAuth)
        ));

        // Non-TM shares are unaffected by guest/read-only.
        let mut plain = minimal_share();
        plain.guest_ok = true;
        assert!(validate_time_machine(&plain).is_ok());
    }

    #[tokio::test]
    async fn world_readable_write_repairs_a_root_only_file() {
        let path = std::env::temp_dir().join(format!("nasty-avahi-{}", Uuid::new_v4()));
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        write_world_readable(&path, "new").await.unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(mode & 0o777, 0o644);
    }

    #[test]
    fn timemachine_avahi_xml_lists_one_dk_per_share_or_none() {
        // No shares → no file.
        assert!(build_timemachine_avahi_xml(&[]).is_none());

        let xml = build_timemachine_avahi_xml(&["TimeMachine".into(), "Backups".into()]).unwrap();
        assert!(xml.contains("<type>_adisk._tcp</type>"));
        assert!(xml.contains("sys=waMa=0,adVF=0x100"));
        assert!(xml.contains("dk0=adVN=TimeMachine,adVF=0x82"));
        assert!(xml.contains("dk1=adVN=Backups,adVF=0x82"));
    }
}
