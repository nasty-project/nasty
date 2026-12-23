//! App runtime management — Docker-based container management via bollard.
//!
//! Two modes:
//! - **Simple**: single-container apps configured via the WebUI form
//!   (image, ports, env, volumes) — managed directly through the Docker API.
//! - **Compose**: multi-container apps from a user-provided docker-compose.yml
//!   — managed via the `docker compose` CLI.
//!
//! Simple apps are labeled with `nasty.managed=true` for identification.
//! Compose apps are discovered by scanning `/var/lib/nasty/apps/` for
//! docker-compose.yml files and using Docker's `com.docker.compose.project` label.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bollard::models::{
    ContainerCreateBody, EndpointIpamConfig, EndpointSettings, HostConfig, Ipam, IpamConfig,
    NetworkCreateRequest, NetworkingConfig, PortBinding, RestartPolicy, RestartPolicyNameEnum,
};
use bollard::query_parameters::{
    CreateContainerOptions, CreateImageOptions, InspectNetworkOptions, ListContainersOptions,
    ListNetworksOptions, LogsOptions, RemoveContainerOptions, StatsOptions, StopContainerOptions,
};
use bollard::{Docker, auth::DockerCredentials};
use chrono::{DateTime, TimeDelta, Utc};
use futures_util::{StreamExt, TryStreamExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{error, info, warn};

pub mod caddy;

#[cfg(test)]
mod compose_yaml_tests;

use caddy::{AppRoute, CaddyApi};
pub use caddy::{CaddyRouteSummary, HostCert};

const STATE_PATH: &str = "/var/lib/nasty/apps-enabled";
const COMPOSE_DIR: &str = "/var/lib/nasty/apps";
const DOCKER_SERVICE: &str = "docker.service";
const DOCKER_PING_TIMEOUT: Duration = Duration::from_secs(3);

/// Stable, relocation-proof home for container persistent data (#436).
/// A symlink whose target is the real appdata subvolume on some
/// bcachefs filesystem — compose files reference `/appdata/<app>/…`,
/// so relocating the subvolume to another filesystem only flips the
/// symlink and never touches bind references.
pub const APPDATA_LINK: &str = "/appdata";
/// Persisted definitions of NASty-managed Docker networks.
const NETWORKS_PATH: &str = "/var/lib/nasty/apps-networks.json";
const REGISTRY_CREDENTIALS_PATH: &str = "/var/lib/nasty/apps-registry-credentials.json";
const COMPOSE_TRANSACTION_FILE: &str = ".nasty-deployment-transaction.json";
static APP_MANIFEST_MUTATIONS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Label applied to all NASty-managed containers.
const LABEL_MANAGED: &str = "nasty.managed";
/// Label storing the app name.
const LABEL_APP_NAME: &str = "nasty.app.name";
/// Label storing the app kind: "simple" or "compose".
const LABEL_APP_KIND: &str = "nasty.app.kind";
/// Label set to "true" when the app was deployed with allow_unsafe.
const LABEL_APP_UNSAFE: &str = "nasty.app.unsafe";
/// Label marking a NASty-managed Docker network (value "true").
const LABEL_NET_MANAGED: &str = "nasty.managed";
/// Label storing a managed network's parent host interface.
const LABEL_NET_PARENT: &str = "nasty.net.parent";
/// Label on a container recording the managed network it's attached to.
const LABEL_APP_NETWORK: &str = "nasty.app.network";
/// Label on a container recording its static IP on the managed network.
const LABEL_APP_NETWORK_IP: &str = "nasty.app.network_ip";

// ── Errors ──────────────────────────────────────────────────────

#[derive(Debug, Error)]
pub enum AppsError {
    #[error("apps runtime is not enabled")]
    NotEnabled,
    #[error("apps runtime is already enabled")]
    AlreadyEnabled,
    #[error("docker is not ready: {0}")]
    NotReady(String),
    #[error("app not found: {0}")]
    AppNotFound(String),
    #[error("app already exists: {0}")]
    AppAlreadyExists(String),
    #[error("docker error: {0}")]
    DockerFailed(String),
    #[error("command failed: {0}")]
    CommandFailed(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("forbidden bind mount: {0}")]
    ForbiddenBind(String),
    #[error("invalid network: {0}")]
    InvalidNetwork(String),
    #[error("invalid app name: {0}")]
    InvalidName(String),
    #[error("invalid registry credential: {0}")]
    InvalidRegistryCredential(String),
}

impl AppsError {
    pub fn code(&self) -> i64 {
        match self {
            Self::NotEnabled => -33001,
            Self::AlreadyEnabled => -33002,
            Self::NotReady(_) => -33003,
            Self::AppNotFound(_) => -33004,
            Self::AppAlreadyExists(_) => -33005,
            Self::DockerFailed(_) => -33006,
            Self::CommandFailed(_) => -33007,
            Self::Io(_) => -33008,
            Self::ForbiddenBind(_) => -33009,
            Self::InvalidNetwork(_) => -33010,
            Self::InvalidName(_) => -33011,
            Self::InvalidRegistryCredential(_) => -33012,
        }
    }
}

fn invalid_name(msg: impl Into<String>) -> AppsError {
    AppsError::InvalidName(msg.into())
}

fn invalid_registry_credential(msg: impl Into<String>) -> AppsError {
    AppsError::InvalidRegistryCredential(msg.into())
}

// ── Registry credentials ────────────────────────────────────────

#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq, Eq)]
pub struct RegistryCredential {
    pub id: String,
    pub label: String,
    pub registry: String,
    pub username: String,
    pub has_secret: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateRegistryCredentialRequest {
    pub label: String,
    /// Registry host and optional port. Schemes and paths are not accepted.
    pub registry: String,
    pub username: String,
    /// Password or personal access token. Never returned by the API.
    pub secret: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct UpdateRegistryCredentialRequest {
    pub id: String,
    pub label: String,
    pub username: String,
    /// Omit to retain the current password/token.
    #[serde(default)]
    pub secret: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredRegistryCredential {
    id: String,
    label: String,
    registry: String,
    username: String,
    secret_encrypted: nasty_common::secrets::EncryptedBlob,
}

impl StoredRegistryCredential {
    fn redacted(&self) -> RegistryCredential {
        RegistryCredential {
            id: self.id.clone(),
            label: self.label.clone(),
            registry: self.registry.clone(),
            username: self.username.clone(),
            has_secret: true,
        }
    }

    fn secret_name(&self) -> String {
        format!("nasty.apps.registry.{}.secret", self.id)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RegistryCredentialsFile {
    #[serde(default)]
    credentials: Vec<StoredRegistryCredential>,
}

fn validate_registry_field(value: &str, field: &str) -> Result<String, AppsError> {
    let value = value.trim();
    if value.is_empty() || value.len() > 255 || value.chars().any(char::is_control) {
        return Err(invalid_registry_credential(format!(
            "{field} must be 1-255 printable characters"
        )));
    }
    Ok(value.to_string())
}

/// Normalize a registry endpoint for both stored credentials and image matching.
/// Docker Hub's three commonly seen hostnames are one authentication domain.
pub fn canonical_registry_host(value: &str) -> Result<String, AppsError> {
    let raw = value.trim();
    if raw.is_empty()
        || raw.chars().any(char::is_whitespace)
        || raw.contains('/')
        || raw.contains('@')
        || raw.contains('?')
        || raw.contains('#')
    {
        return Err(invalid_registry_credential(
            "registry must be a host with an optional port, without a scheme or path",
        ));
    }

    let parsed = reqwest::Url::parse(&format!("https://{raw}"))
        .map_err(|_| invalid_registry_credential("registry is not a valid host[:port]"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| invalid_registry_credential("registry host is missing"))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err(invalid_registry_credential("registry host is missing"));
    }
    let host = match host.as_str() {
        "docker.io" | "index.docker.io" | "registry-1.docker.io" => "docker.io".to_string(),
        _ if host.contains(':') => format!("[{host}]"),
        _ => host,
    };
    Ok(match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedImageRef {
    pub registry: String,
    pub repository: String,
    pub from_image: String,
    pub reference: String,
}

pub fn parse_image_ref(image: &str) -> Result<ParsedImageRef, AppsError> {
    let image = image.trim();
    if image.is_empty() || image.chars().any(char::is_whitespace) {
        return Err(invalid_registry_credential(
            "image reference is empty or invalid",
        ));
    }

    let (name, reference) = if let Some((name, digest)) = image.rsplit_once('@') {
        if name.is_empty() || name.contains('@') || digest.is_empty() || !digest.contains(':') {
            return Err(invalid_registry_credential("image digest is invalid"));
        }
        // `repo:tag@sha256:...` is valid, but Docker's image-create API takes
        // the digest in its `tag` query parameter, so do not also retain the tag.
        let last_slash = name.rfind('/');
        let last_colon = name.rfind(':');
        let name = last_colon
            .filter(|colon| last_slash.is_none_or(|slash| *colon > slash))
            .map_or(name, |colon| &name[..colon]);
        (name, digest)
    } else {
        let last_slash = image.rfind('/');
        let last_colon = image.rfind(':');
        if let Some(colon) =
            last_colon.filter(|colon| last_slash.is_none_or(|slash| *colon > slash))
        {
            let (name, tag) = image.split_at(colon);
            let tag = &tag[1..];
            if name.is_empty() || tag.is_empty() {
                return Err(invalid_registry_credential("image tag is invalid"));
            }
            (name, tag)
        } else {
            (image, "latest")
        }
    };

    let (registry, repository) = match name.split_once('/') {
        Some((first, rest))
            if first == "localhost" || first.contains('.') || first.contains(':') =>
        {
            if rest.is_empty() {
                return Err(invalid_registry_credential("image repository is missing"));
            }
            (canonical_registry_host(first)?, rest.to_string())
        }
        Some(_) => ("docker.io".to_string(), name.to_string()),
        None => ("docker.io".to_string(), format!("library/{name}")),
    };

    Ok(ParsedImageRef {
        registry,
        repository,
        from_image: name.to_string(),
        reference: reference.to_string(),
    })
}

async fn load_registry_credentials() -> Result<RegistryCredentialsFile, AppsError> {
    let content = match tokio::fs::read_to_string(REGISTRY_CREDENTIALS_PATH).await {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(RegistryCredentialsFile::default());
        }
        Err(error) => {
            return Err(AppsError::CommandFailed(format!(
                "read registry credentials: {error}"
            )));
        }
    };
    serde_json::from_str(&content)
        .map_err(|error| AppsError::CommandFailed(format!("parse registry credentials: {error}")))
}

async fn save_registry_credentials(state: &RegistryCredentialsFile) -> Result<(), AppsError> {
    let path = Path::new(REGISTRY_CREDENTIALS_PATH);
    let parent = path
        .parent()
        .ok_or_else(|| AppsError::CommandFailed("credential state has no parent".into()))?;
    tokio::fs::create_dir_all(parent).await?;
    let temp = parent.join(format!(
        ".apps-registry-credentials.{}.tmp",
        uuid::Uuid::new_v4()
    ));
    let json = serde_json::to_vec_pretty(state)
        .map_err(|error| AppsError::CommandFailed(format!("serialize credentials: {error}")))?;
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    let result = async {
        let mut file = options.open(&temp).await?;
        file.write_all(&json).await?;
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(&temp, path).await?;
        let directory = tokio::fs::File::open(parent).await?;
        directory.sync_all().await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    result.map_err(AppsError::Io)
}

async fn apps_referencing_registry_credential(id: &str) -> Result<Vec<String>, AppsError> {
    let _guard = APP_MANIFEST_MUTATIONS.lock().await;
    let mut references = Vec::new();
    let mut entries = match tokio::fs::read_dir(COMPOSE_DIR).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(references),
        Err(error) => return Err(AppsError::Io(error)),
    };
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
            continue;
        }
        let content = tokio::fs::read_to_string(&path).await?;
        let manifest: serde_json::Value = serde_json::from_str(&content).map_err(|error| {
            AppsError::CommandFailed(format!("parse app metadata {}: {error}", path.display()))
        })?;
        let is_referenced = manifest
            .get("registry_credential_ids")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|ids| ids.iter().any(|value| value.as_str() == Some(id)));
        if is_referenced {
            references.push(
                path.file_stem()
                    .and_then(|name| name.to_str())
                    .unwrap_or("<unknown>")
                    .to_string(),
            );
        }
    }
    references.sort();
    Ok(references)
}

/// Validate an app name that may already exist on disk. Older releases allowed
/// dots, so lifecycle operations retain that safe single-component grammar.
pub fn validate_app_name(name: &str) -> Result<(), AppsError> {
    let mut chars = name.chars();
    if name.is_empty() || name.len() > 250 {
        return Err(invalid_name("name must be 1-250 bytes"));
    }
    if !chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(invalid_name(
            "existing app names must be a single component of [A-Za-z0-9._-] starting with a letter or number",
        ));
    }
    Ok(())
}

/// Validate names for new apps. This grammar is stable across filesystem,
/// Docker, Compose, Caddy route, and URL path identifiers.
pub fn validate_new_app_name(name: &str) -> Result<(), AppsError> {
    let mut bytes = name.bytes();
    if name.is_empty() || name.len() > 63 {
        return Err(invalid_name("name must be 1-63 bytes"));
    }
    if !bytes
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        || !bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        return Err(invalid_name(
            "new app names must match [a-z0-9][a-z0-9_-]{0,62}",
        ));
    }
    Ok(())
}

fn validate_volume_name(name: &str) -> Result<(), AppsError> {
    if name.is_empty() || name.len() > 255 {
        return Err(invalid_name("volume name must be 1-255 bytes"));
    }
    if matches!(name, "." | "..") || name.contains('/') || name.chars().any(char::is_control) {
        return Err(invalid_name(
            "volume name must be one normal path component without control characters",
        ));
    }
    Ok(())
}

fn validate_auto_volume_names(req: &InstallAppRequest) -> Result<(), AppsError> {
    for volume in &req.volumes {
        if volume.host_path.is_empty() {
            validate_volume_name(&volume.name)?;
        }
    }
    Ok(())
}

pub fn validate_new_app_request(req: &InstallAppRequest) -> Result<(), AppsError> {
    validate_new_app_name(&req.name)?;
    validate_auto_volume_names(req)
}

fn validate_existing_app_request(req: &InstallAppRequest) -> Result<(), AppsError> {
    validate_app_name(&req.name)?;
    validate_auto_volume_names(req)
}

// ── Managed Docker networks ─────────────────────────────────────

/// Lightweight host-interface fact the network validator needs. Built
/// by the engine layer from `nasty-system`'s interface list so this
/// crate stays free of a `nasty-system` dependency.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct IfaceInfo {
    pub name: String,
    /// "physical" | "infiniband" | "bond" | "vlan" | "bridge" | "tunnel".
    pub kind: String,
    /// True when this NIC is enslaved to a bridge (so it's an invalid
    /// macvlan/ipvlan parent — the bridge should be used instead).
    pub bridge_member: bool,
}

/// A NASty-managed Docker network. Persisted to [`NETWORKS_PATH`] and
/// materialized via bollard. `host_shim` is honored only for macvlan
/// (see the engine's shim wiring) and defaults off.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ManagedNetwork {
    pub name: String,
    /// "bridge" | "macvlan" | "ipvlan".
    pub driver: String,
    /// Host interface/bridge for macvlan/ipvlan; absent for bridge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subnet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_range: Option<String>,
    /// 802.1q tag; the effective docker parent becomes `parent.vlan`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vlan: Option<u16>,
    /// macvlan only: create a host-side shim so host↔container works.
    #[serde(default)]
    pub host_shim: bool,
    /// The host's address on the container subnet (CIDR) for the shim.
    /// Required when `host_shim` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shim_ip: Option<String>,
}

/// On-disk shape for [`NETWORKS_PATH`].
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ManagedNetworksFile {
    #[serde(default)]
    networks: Vec<ManagedNetwork>,
}

/// `apps.networks.list` row: the spec plus live-state annotations.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct NetworkSummary {
    #[serde(flatten)]
    pub spec: ManagedNetwork,
    /// Present in Docker right now.
    pub exists: bool,
    /// Created/labeled by NASty (vs a pre-existing Docker network).
    pub managed: bool,
    /// Container names currently attached (drives remove-refusal + UI).
    #[serde(default)]
    pub attached_apps: Vec<String>,
}

fn invalid_net(msg: impl Into<String>) -> AppsError {
    AppsError::InvalidNetwork(msg.into())
}

/// Parse `addr/prefix` into `(IpAddr, prefix_len)`.
fn parse_cidr(s: &str) -> Option<(std::net::IpAddr, u8)> {
    let (addr, prefix) = s.split_once('/')?;
    let ip: std::net::IpAddr = addr.trim().parse().ok()?;
    let p: u8 = prefix.trim().parse().ok()?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    (p <= max).then_some((ip, p))
}

/// Network address of `ip` masked to `prefix` bits, as a u128 (v4 in low bits).
fn mask_ip(ip: std::net::IpAddr, prefix: u8) -> u128 {
    let (bits, total) = match ip {
        std::net::IpAddr::V4(v4) => (u32::from(v4) as u128, 32u8),
        std::net::IpAddr::V6(v6) => (u128::from(v6), 128u8),
    };
    if prefix == 0 {
        return 0;
    }
    let shift = total - prefix;
    (bits >> shift) << shift
}

/// True iff `ip` falls within `cidr`. `None` on malformed input.
pub fn cidr_contains_ip(cidr: &str, ip: &str) -> Option<bool> {
    let (net, prefix) = parse_cidr(cidr)?;
    let addr: std::net::IpAddr = ip.trim().parse().ok()?;
    if net.is_ipv4() != addr.is_ipv4() {
        return Some(false);
    }
    Some(mask_ip(net, prefix) == mask_ip(addr, prefix))
}

/// True iff `inner` CIDR is fully contained in `outer` CIDR. `None` on malformed input.
fn cidr_contains_net(outer: &str, inner: &str) -> Option<bool> {
    let (_, outer_prefix) = parse_cidr(outer)?;
    let (inner_ip, inner_prefix) = parse_cidr(inner)?;
    if inner_prefix < outer_prefix {
        return Some(false);
    }
    cidr_contains_ip(outer, &inner_ip.to_string())
}

/// macvlan/ipvlan containers get their own LAN IP and have no presence
/// at `127.0.0.1:<host_port>`, so published host ports (and the Caddy
/// ingress that depends on them) are meaningless. Returns the rejection
/// reason when the combination is incompatible.
fn ingress_incompatible(driver: &str, has_host_ports: bool) -> Option<&'static str> {
    if matches!(driver, "macvlan" | "ipvlan") && has_host_ports {
        Some(
            "macvlan/ipvlan apps get their own LAN IP and cannot also publish host ports; \
             remove host-port mappings or choose a bridge network",
        )
    } else {
        None
    }
}

/// Validate a network spec against the set of host interfaces. Pure +
/// dependency-free for unit testing.
fn validate_network_spec(spec: &ManagedNetwork, ifaces: &[IfaceInfo]) -> Result<(), AppsError> {
    if spec.name.is_empty()
        || spec.name.len() > 64
        || !spec
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(invalid_net(
            "network name must be 1-64 chars of [A-Za-z0-9._-]",
        ));
    }
    if !matches!(spec.driver.as_str(), "bridge" | "macvlan" | "ipvlan") {
        return Err(invalid_net("driver must be bridge, macvlan, or ipvlan"));
    }
    // Host↔container shim (#448): only valid on macvlan, needs a subnet to
    // route and a host address (shim_ip) inside it, distinct from the
    // gateway. The mgmt-interface refusal lives in the engine RPC arm,
    // which knows the management iface.
    if spec.host_shim {
        if spec.driver != "macvlan" {
            return Err(invalid_net(
                "host shim is only supported on macvlan networks",
            ));
        }
        let subnet = spec
            .subnet
            .as_deref()
            .ok_or_else(|| invalid_net("host shim requires the network to have a subnet"))?;
        let shim_ip = spec
            .shim_ip
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                invalid_net("host shim requires a shim_ip (the host's address on the subnet)")
            })?;
        // shim_ip is stored as a static host address (CIDR, e.g. 192.168.1.2/24);
        // the containment and gateway checks compare the bare address.
        let shim_addr = shim_ip.split('/').next().unwrap_or(shim_ip);
        if cidr_contains_ip(subnet, shim_addr) != Some(true) {
            return Err(invalid_net(format!(
                "shim_ip '{shim_ip}' is not within subnet '{subnet}'"
            )));
        }
        if spec.gateway.as_deref() == Some(shim_addr) {
            return Err(invalid_net("shim_ip must differ from the gateway"));
        }
    }
    let needs_parent = matches!(spec.driver.as_str(), "macvlan" | "ipvlan");
    match (&spec.parent, needs_parent) {
        (Some(p), true) => {
            if let Some(v) = spec.vlan
                && !(1..=4094).contains(&v)
            {
                return Err(invalid_net("vlan tag must be 1-4094"));
            }
            match ifaces.iter().find(|i| &i.name == p) {
                None => return Err(invalid_net(format!("parent interface '{p}' not found"))),
                Some(i) if i.bridge_member => {
                    return Err(invalid_net(format!(
                        "'{p}' is enslaved to a bridge; use the bridge itself as the parent"
                    )));
                }
                Some(i) if i.kind == "infiniband" => {
                    return Err(invalid_net(format!(
                        "'{p}' is an InfiniBand (IPoIB) interface — macvlan/ipvlan \
                         require an Ethernet parent"
                    )));
                }
                Some(_) => {}
            }
        }
        (Some(_), false) => return Err(invalid_net("bridge driver does not take a parent")),
        (None, true) => {
            return Err(invalid_net(format!(
                "{} requires a parent interface",
                spec.driver
            )));
        }
        (None, false) => {}
    }
    match &spec.subnet {
        Some(subnet) => {
            if parse_cidr(subnet).is_none() {
                return Err(invalid_net(format!("invalid subnet CIDR '{subnet}'")));
            }
            if let Some(gw) = &spec.gateway
                && cidr_contains_ip(subnet, gw) != Some(true)
            {
                return Err(invalid_net(format!(
                    "gateway '{gw}' is not within subnet '{subnet}'"
                )));
            }
            if let Some(range) = &spec.ip_range
                && cidr_contains_net(subnet, range) != Some(true)
            {
                return Err(invalid_net(format!(
                    "ip_range '{range}' is not within subnet '{subnet}'"
                )));
            }
        }
        None if spec.gateway.is_some() || spec.ip_range.is_some() => {
            return Err(invalid_net("gateway/ip_range require a subnet"));
        }
        None => {}
    }
    Ok(())
}

/// Boot-reconcile decision (pure, testable): which persisted networks
/// are missing from Docker and recreatable, vs skipped because their
/// parent interface is gone.
#[derive(Debug, PartialEq, Default)]
struct ReconcilePlan {
    to_create: Vec<String>,
    skipped_missing_parent: Vec<String>,
}

fn reconcile_plan(
    persisted: &[ManagedNetwork],
    docker_names: &[String],
    iface_names: &[String],
) -> ReconcilePlan {
    let mut plan = ReconcilePlan::default();
    for n in persisted {
        if docker_names.iter().any(|d| d == &n.name) {
            continue; // already present
        }
        match &n.parent {
            Some(p) if !iface_names.iter().any(|i| i == p) => {
                plan.skipped_missing_parent.push(n.name.clone());
            }
            _ => plan.to_create.push(n.name.clone()),
        }
    }
    plan
}

fn load_networks() -> ManagedNetworksFile {
    match std::fs::read_to_string(NETWORKS_PATH) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
            warn!("failed to parse {NETWORKS_PATH}, ignoring: {e}");
            ManagedNetworksFile::default()
        }),
        Err(_) => ManagedNetworksFile::default(),
    }
}

async fn save_networks(f: &ManagedNetworksFile) -> Result<(), AppsError> {
    let json = serde_json::to_string_pretty(f)
        .map_err(|e| AppsError::CommandFailed(format!("serialize networks: {e}")))?;
    tokio::fs::write(NETWORKS_PATH, json).await?;
    Ok(())
}

/// Validate the `host_path` of every volume in a simple-app install/update.
/// Mirrors the compose-side validator: bind mounts to `/`, anything containing
/// `..`, and any path under `/var/lib/nasty/` (except the app's own dir) are
/// rejected outright. In strict mode (allow_unsafe == false), bind mounts
/// must additionally fall under the app's data dir or `/fs/`.
fn projected_canonical_path(path: &str) -> PathBuf {
    let original = PathBuf::from(path);
    if !original.is_absolute() {
        return original;
    }

    let mut existing = original.as_path();
    let mut missing = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        missing.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            break;
        };
        existing = parent;
    }

    let mut resolved = std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    for component in missing.into_iter().rev() {
        resolved.push(component);
    }
    resolved
}

fn path_within(path: &Path, root: &str) -> bool {
    let root = projected_canonical_path(root);
    root != Path::new("/") && path.starts_with(root)
}

pub fn validate_simple_volumes(
    app_name: &str,
    storage_base: &str,
    volumes: &[AppVolume],
    allow_unsafe: bool,
) -> Result<(), AppsError> {
    let app_data_dir = format!("{}/{}", storage_base.trim_end_matches('/'), app_name);
    for v in volumes {
        // Empty host_path is fine — the install path auto-generates one
        // under the storage base.
        if v.host_path.is_empty() {
            continue;
        }
        let src = &v.host_path;

        if src.contains("..") {
            return Err(AppsError::ForbiddenBind(format!(
                "'{src}' escapes via '..'"
            )));
        }
        let resolved = projected_canonical_path(src);
        if resolved == Path::new("/") {
            return Err(AppsError::ForbiddenBind(
                "host root '/' is never allowed as a bind mount".to_string(),
            ));
        }
        let in_app_dir = path_within(&resolved, &app_data_dir);
        // Engine state dir is off-limits even with allow_unsafe — that's where
        // auth.json, settings.json, audit.log, OIDC client secrets live.
        let in_engine_state = path_within(&resolved, "/var/lib/nasty");
        if in_engine_state && !in_app_dir {
            return Err(AppsError::ForbiddenBind(format!(
                "'{src}' targets engine state — not allowed even with allow_unsafe"
            )));
        }

        if !allow_unsafe {
            // `/appdata` is the stable symlink onto the appdata
            // subvolume (#436) — inside the sandbox by definition.
            let allowed =
                in_app_dir || path_within(&resolved, APPDATA_LINK) || path_within(&resolved, "/fs");
            if !allowed {
                return Err(AppsError::ForbiddenBind(format!(
                    "'{src}' is outside '{app_data_dir}/', '/appdata/' and '/fs/'. Set allow_unsafe to override."
                )));
            }
        }
    }
    Ok(())
}

impl From<bollard::errors::Error> for AppsError {
    fn from(e: bollard::errors::Error) -> Self {
        Self::DockerFailed(e.to_string())
    }
}

/// Parse `user:` into (uid, gid). Compose accepts `1000`, `1000:1000`,
/// `username`, `username:groupname`. We resolve only numeric forms —
/// resolving usernames would require reading /etc/passwd off the host
/// (which is fine in principle, just punted for v1 to keep the surface
/// small). Returns None for non-numeric or missing.
fn parse_user_field(v: &serde_json::Value) -> Option<(u32, Option<u32>)> {
    let s = v.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    let (uid_part, gid_part) = match s.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (s, None),
    };
    let uid: u32 = uid_part.parse().ok()?;
    let gid: Option<u32> = gid_part.and_then(|g| g.parse().ok());
    Some((uid, gid))
}

/// Pull PUID/PGID out of an `environment:` block (LinuxServer.io
/// convention). Both list form (`- PUID=1000`) and map form
/// (`PUID: 1000`) are supported.
fn parse_puid_pgid(env: &serde_json::Value) -> Option<(u32, Option<u32>)> {
    let mut puid: Option<u32> = None;
    let mut pgid: Option<u32> = None;
    let assign = |key: &str, value: &str, puid: &mut Option<u32>, pgid: &mut Option<u32>| match key
    {
        "PUID" => *puid = value.parse().ok(),
        "PGID" => *pgid = value.parse().ok(),
        _ => {}
    };
    if let Some(map) = env.as_object() {
        for (k, v) in map {
            let value = match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                _ => continue,
            };
            assign(k, &value, &mut puid, &mut pgid);
        }
    } else if let Some(list) = env.as_array() {
        for item in list {
            if let Some(s) = item.as_str()
                && let Some((k, v)) = s.split_once('=')
            {
                assign(k, v, &mut puid, &mut pgid);
            }
        }
    }
    puid.map(|u| (u, pgid))
}

/// Extract the host path of one volume entry. Compose accepts:
/// short-form `"src:dst[:opts]"` and long-form
/// `{ type: bind, source: ..., target: ... }`. Named volumes (`data:/x`)
/// and tmpfs/npipe are skipped.
fn extract_bind_source_target(entry: &serde_json::Value) -> Option<(String, String)> {
    match entry {
        serde_json::Value::String(s) => {
            // "src:dst[:opts]" — only the host bind case has an absolute
            // src starting with '/'. Named volumes look like "data:/path".
            let mut parts = s.splitn(3, ':');
            let src = parts.next()?.to_string();
            let dst = parts.next()?.to_string();
            if !src.starts_with('/') {
                return None;
            }
            Some((src, dst))
        }
        serde_json::Value::Object(map) => {
            let kind = map.get("type").and_then(|v| v.as_str()).unwrap_or("volume");
            if kind != "bind" {
                return None;
            }
            let src = map.get("source").and_then(|v| v.as_str())?.to_string();
            let dst = map.get("target").and_then(|v| v.as_str())?.to_string();
            if !src.starts_with('/') {
                return None;
            }
            Some((src, dst))
        }
        _ => None,
    }
}

/// Shared parser for Compose inspection, editor validation and deploy policy.
/// Default duplicate-key rejection and alias/resource budgets stay enabled.
/// YAML merges are expanded before policy inspection. Include/filesystem and
/// environment-interpolation features are disabled; Docker handles its own
/// interpolation later, without the policy parser reading files or secrets.
pub fn parse_compose_yaml(yaml: &str) -> Result<serde_json::Value, ComposeYamlError> {
    serde_saphyr::from_str(yaml).map_err(ComposeYamlError)
}

/// A location-aware YAML error that does not render raw Compose source snippets.
#[derive(Debug)]
pub struct ComposeYamlError(serde_saphyr::Error);

impl ComposeYamlError {
    pub fn line(&self) -> Option<u32> {
        self.0
            .location()
            .and_then(|location| u32::try_from(location.line()).ok())
    }
}

impl std::fmt::Display for ComposeYamlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0.without_snippet())
    }
}

impl std::error::Error for ComposeYamlError {}

/// Walk a parsed compose YAML and extract every bind-mount paired with
/// its service's expected (uid, gid). The expected ids come from the
/// service's `user:` field, falling back to PUID/PGID env vars when
/// `user:` isn't set (LinuxServer.io style images).
pub fn extract_compose_binds(yaml: &str) -> Vec<ComposeBind> {
    let parsed = match parse_compose_yaml(yaml) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let services = match parsed.get("services").and_then(|s| s.as_object()) {
        Some(s) => s,
        None => return Vec::new(),
    };
    let mut binds = Vec::new();
    for (svc_name, svc) in services {
        let user = svc
            .get("user")
            .and_then(parse_user_field)
            .or_else(|| svc.get("environment").and_then(parse_puid_pgid));
        let (expected_uid, expected_gid) = match user {
            Some((u, g)) => (Some(u), g),
            None => (None, None),
        };
        let volumes = match svc.get("volumes").and_then(|v| v.as_array()) {
            Some(v) => v,
            None => continue,
        };
        for entry in volumes {
            if let Some((src, dst)) = extract_bind_source_target(entry) {
                binds.push(ComposeBind {
                    service: svc_name.clone(),
                    host_path: src,
                    mount_path: dst,
                    expected_uid,
                    expected_gid,
                });
            }
        }
    }
    binds
}

/// Parse `docker compose config` stderr into per-line diagnostics
/// (#439). Strips the temp-file path (meaningless to the user) and
/// extracts `line N` references where the YAML layer names one.
/// Warning noise from the compose CLI is dropped — only the failure
/// text survives. Pure; unit-tested.
fn parse_compose_diagnostics(stderr: &str, tmp_path: &str) -> Vec<ComposeDiagnostic> {
    let mut out = Vec::new();
    for raw in stderr.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        // Progress/warning chatter ("WARN[0000] the attribute `version`
        // is obsolete", `level=warning msg=…`), not validation findings.
        if line.starts_with("WARN") || line.contains("level=warning") {
            continue;
        }
        let message = line.replace(tmp_path, "docker-compose.yml");
        out.push(ComposeDiagnostic {
            line: extract_line_number(&message),
            message,
        });
    }
    out
}

/// Find a 1-based `line <N>` reference in a yaml error message
/// ("yaml: line 9: did not find expected key", "  line 4: cannot
/// unmarshal …"). go-yaml and serde-saphyr both report 1-based lines.
fn extract_line_number(msg: &str) -> Option<u32> {
    let pos = msg.find("line ")?;
    let digits: String = msg[pos + 5..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// Best-effort 1-based line number of the first occurrence of `needle`
/// in `haystack`. Used to underline the offending volume entry in the
/// compose editor.
fn find_line(haystack: &str, needle: &str) -> Option<u32> {
    for (i, line) in haystack.lines().enumerate() {
        if line.contains(needle) {
            return Some((i + 1) as u32);
        }
    }
    None
}

/// If `path` is `/fs/<X>/…`, return `Some("X")`. Otherwise `None`
/// (bare `/fs`, `/fs/`, or anything outside `/fs/`). This is just
/// string parsing — `fs_root_is_mounted` below does the actual
/// stat() check. Split out so it can be unit-tested without
/// touching the real `/fs`.
fn fs_root_segment(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/fs/")?;
    let seg = rest.split('/').next()?;
    if seg.is_empty() { None } else { Some(seg) }
}

/// True when a bind path's first `/fs/<X>/` segment names an actual
/// mounted filesystem. Compares the `st_dev` of `/fs/<X>` against
/// `/fs` — they only differ when `<X>` is a separate mountpoint, so
/// a stale rootfs directory from a previous buggy run still reports
/// as not-mounted. Paths outside `/fs/` (allow_unsafe territory)
/// pass through as true — they're the user's responsibility, not
/// ours to manage.
fn fs_root_is_mounted(path: &str) -> bool {
    let Some(fs_name) = fs_root_segment(path) else {
        // Either the path isn't under /fs/ at all, or it's the bare
        // /fs root — pre-creating that is not a thing we'd ever do.
        return path.strip_prefix("/fs/").is_none();
    };
    use std::os::unix::fs::MetadataExt;
    let fs_path = format!("/fs/{fs_name}");
    let (Ok(child), Ok(parent)) = (std::fs::metadata(&fs_path), std::fs::metadata("/fs")) else {
        return false;
    };
    child.dev() != parent.dev()
}

/// Keep the filesystem mount busy for the lifetime of the returned handle.
/// Opening before checking closes the race where an unmount could otherwise
/// expose a stale rootfs directory between validation and a destructive write.
async fn mounted_fs_lease(path: &str) -> Result<tokio::fs::File, AppsError> {
    let fs_name = fs_root_segment(path).ok_or_else(|| {
        AppsError::CommandFailed(format!("path '{path}' is not on a managed filesystem"))
    })?;
    let fs_root = format!("/fs/{fs_name}");
    let lease = tokio::fs::File::open(&fs_root)
        .await
        .map_err(|error| AppsError::CommandFailed(format!("open {fs_root}: {error}")))?;
    use std::os::unix::fs::MetadataExt;
    let lease_metadata = lease
        .metadata()
        .await
        .map_err(|error| AppsError::CommandFailed(format!("stat open {fs_root}: {error}")))?;
    let current_metadata = tokio::fs::metadata(&fs_root)
        .await
        .map_err(|error| AppsError::CommandFailed(format!("stat {fs_root}: {error}")))?;
    let parent_metadata = tokio::fs::metadata("/fs")
        .await
        .map_err(|error| AppsError::CommandFailed(format!("stat /fs: {error}")))?;
    if lease_metadata.dev() == parent_metadata.dev()
        || lease_metadata.dev() != current_metadata.dev()
    {
        return Err(AppsError::CommandFailed(format!(
            "filesystem '{fs_name}' is not mounted at {fs_root}"
        )));
    }
    Ok(lease)
}

/// Security half of the bind validator: no `..` traversal, no host
/// root, no engine state, must be absolute. These failures are
/// admin-policy violations the user can't fix from the wizard — the
/// volume-warning code skips them silently because surfacing them
/// would just be noise.
fn validate_chown_target_security(host_path: &str) -> Result<PathBuf, AppsError> {
    let path = Path::new(host_path);
    if !path.is_absolute() {
        return Err(AppsError::ForbiddenBind(format!(
            "'{host_path}' is not absolute"
        )));
    }
    if path
        .components()
        .any(|component| component == std::path::Component::ParentDir)
    {
        return Err(AppsError::ForbiddenBind(format!(
            "'{host_path}' contains '..'"
        )));
    }
    let normalized: PathBuf = path.components().collect();
    if normalized == Path::new("/") {
        return Err(AppsError::ForbiddenBind(
            "host root '/' is never allowed".to_string(),
        ));
    }
    if normalized == Path::new("/fs") {
        return Err(AppsError::ForbiddenBind(
            "filesystem root '/fs' is never allowed".to_string(),
        ));
    }
    if normalized.starts_with("/var/lib/nasty") {
        return Err(AppsError::ForbiddenBind(format!(
            "'{host_path}' targets engine state"
        )));
    }
    Ok(normalized)
}

/// Filesystem-existence half of the bind validator: a path of the
/// form `/fs/<X>/…` requires `<X>` to be a real mounted bcachefs
/// filesystem. Without this guard, `precreate_compose_binds` would
/// `mkdir -p` the path on rootfs, which a) pollutes `/fs` with
/// phantom entries from typos and b) silently masks "wrong
/// filesystem name" mistakes. Unlike the security checks, this one
/// is user-fixable — the volume-warning code surfaces it as a hard
/// error in the wizard so the user sees what's wrong with their
/// compose.
fn validate_fs_root_mounted(host_path: &str) -> Result<(), AppsError> {
    if let Some(fs_name) = fs_root_segment(host_path)
        && !fs_root_is_mounted(host_path)
    {
        return Err(AppsError::ForbiddenBind(format!(
            "filesystem '{fs_name}' is not mounted at /fs/{fs_name} — fix the bind source path"
        )));
    }
    Ok(())
}

/// Full bind validator used by `fix_volume_perms` and the
/// pre-create step. Combines the security and FS-mounted checks.
fn validate_chown_target(host_path: &str) -> Result<PathBuf, AppsError> {
    let normalized = validate_chown_target_security(host_path)?;
    validate_fs_root_mounted(&normalized.to_string_lossy())?;
    Ok(normalized)
}

fn existing_chown_target(host_path: &str) -> Result<PathBuf, AppsError> {
    let normalized = validate_chown_target(host_path)?;
    let metadata = std::fs::symlink_metadata(&normalized)
        .map_err(|error| AppsError::CommandFailed(format!("stat({host_path}): {error}")))?;
    if metadata.file_type().is_symlink() {
        return Err(AppsError::ForbiddenBind(format!(
            "'{host_path}' is a symbolic link"
        )));
    }
    let canonical = std::fs::canonicalize(&normalized)
        .map_err(|error| AppsError::CommandFailed(format!("canonicalize({host_path}): {error}")))?;
    validate_chown_target(&canonical.to_string_lossy())?;
    Ok(canonical)
}

fn chown_args(owner: &str, target: &Path, recursive: bool) -> Vec<String> {
    let mut args = vec!["-h".to_string()];
    if recursive {
        args.extend([
            "-R".to_string(),
            "-P".to_string(),
            "--preserve-root".to_string(),
        ]);
    }
    args.extend([
        "--".to_string(),
        owner.to_string(),
        target.to_string_lossy().into_owned(),
    ]);
    args
}

/// Parse a Docker image `User` field (e.g. `1000`, `1000:1000`, `nonroot`,
/// `nonroot:nonroot`) into a numeric (uid, gid). Returns `None` when the
/// image runs as root or we can't resolve a named user without reading
/// the image's `/etc/passwd` — see the well-known-names table below for
/// the named users we *can* resolve cheaply.
///
/// Used both by the simple-install chown step and (planned) as a fallback
/// for compose deploys whose service has no explicit `user:` field. The
/// compose path's existing logic in `extract_compose_binds` only reads
/// numeric users from the YAML; this is image-level fallback.
fn parse_image_user(user_field: &str) -> Option<(u32, u32)> {
    let s = user_field.trim();
    if s.is_empty() {
        return None;
    }
    let (u_part, g_part) = match s.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (s, None),
    };
    // root → no chown needed (root can always write).
    if u_part == "0" || u_part == "root" {
        return None;
    }
    // Numeric path.
    if let Ok(uid) = u_part.parse::<u32>() {
        let gid = g_part.and_then(|g| g.parse::<u32>().ok()).unwrap_or(uid);
        return Some((uid, gid));
    }
    // Named user — resolve via a small well-known table. We deliberately
    // don't `docker create` a temp container to read /etc/passwd: that
    // adds a side-effect on Docker state for what should be a pure
    // metadata lookup. Apps using non-well-known named users still work
    // if the operator pre-creates a host_path with correct ownership and
    // re-deploys with that host_path filled in.
    let uid = well_known_user_uid(u_part)?;
    let gid = match g_part {
        None => uid,
        Some(g) => g
            .parse::<u32>()
            .ok()
            .or_else(|| well_known_user_uid(g))
            .unwrap_or(uid),
    };
    Some((uid, gid))
}

/// Maps a small set of conventional named users to their canonical UIDs.
/// Currently just `nonroot` (the distroless convention, UID 65532) — the
/// case that brought us here via the haze launch.
fn well_known_user_uid(name: &str) -> Option<u32> {
    match name {
        "nonroot" => Some(65532),
        _ => None,
    }
}

/// Look up the image's `Config.User` via the local Docker daemon and
/// translate it through [`parse_image_user`]. Returns `None` when the
/// image runs as root, the User field is unset/unresolvable, or the
/// local inspect itself fails (the install will still proceed; we'll
/// just leave the auto-created volume dirs root-owned and the container
/// may or may not work depending on its expectations).
async fn resolve_image_chown_target(docker: &Docker, image: &str) -> Option<(u32, u32)> {
    let inspected = match docker.inspect_image(image).await {
        Ok(i) => i,
        Err(e) => {
            warn!("apps: inspect_image({image}) failed: {e} — skipping auto-chown");
            return None;
        }
    };
    let user_field = inspected.config?.user?;
    let resolved = parse_image_user(&user_field);
    if resolved.is_none() && !user_field.is_empty() && user_field != "root" && user_field != "0" {
        // Surface the case where we have a User but couldn't translate it.
        // Without this hint the operator just sees the container fail to
        // write and has to guess what went wrong.
        warn!(
            "apps: image {image} runs as '{user_field}' which isn't numeric or in the \
             well-known table — auto-created volume dirs will be root-owned. \
             Re-deploy with a pre-chowned host_path to fix."
        );
    }
    resolved
}

/// Poll the just-started container for a short grace window and report
/// crash-loop conditions back to the caller. Returns `Some(reason)` when
/// the container exited (with the exit code), is actively cycling
/// (`RestartCount > 0`), or is dead — all of which mean the install
/// should be rolled back. Returns `None` when the container is running
/// at the end of the window, which is the happy path.
///
/// The 5s window is enough to catch fast-failures (bad env vars, missing
/// permissions on a bind mount, image entrypoint bombing out) without
/// false-positiving slow-starters: a real app should at minimum survive
/// past its argv parsing in 5 seconds.
async fn detect_install_crash(docker: &Docker, cname: &str) -> Option<String> {
    const GRACE_TICKS: u32 = 10;
    const TICK_MS: u64 = 500;
    for _ in 0..GRACE_TICKS {
        tokio::time::sleep(std::time::Duration::from_millis(TICK_MS)).await;
        let inspect = match docker.inspect_container(cname, None).await {
            Ok(i) => i,
            // Inspect failures during startup are transient enough that
            // bailing here would over-rollback; just try again next tick.
            Err(_) => continue,
        };
        // `restart_count` lives on the inspect response itself, not on the
        // nested `state` struct (it counts restarts across the container's
        // lifetime, not the current state's lifetime).
        let restart_count = inspect.restart_count.unwrap_or(0);
        let Some(state) = inspect.state else { continue };
        let status = state.status.map(|s| format!("{s:?}").to_lowercase());
        match status.as_deref() {
            Some("exited") | Some("dead") => {
                let exit_code = state.exit_code.unwrap_or(-1);
                let tail = recent_logs(docker, cname, 20).await;
                return Some(format!(
                    "exited with status {exit_code}; recent logs:\n{tail}"
                ));
            }
            Some("restarting") if restart_count >= 1 => {
                let tail = recent_logs(docker, cname, 20).await;
                return Some(format!(
                    "container is in restart loop ({restart_count} restarts so far); recent logs:\n{tail}"
                ));
            }
            _ => {}
        }
    }
    None
}

/// Fetch the last N log lines from a container, joined as a single string.
/// Best-effort: returns `(no logs)` on any failure so callers can embed
/// the result in error messages without further error handling.
async fn recent_logs(docker: &Docker, cname: &str, tail: u32) -> String {
    use bollard::query_parameters::LogsOptions;
    let opts = LogsOptions {
        stdout: true,
        stderr: true,
        tail: tail.to_string(),
        ..Default::default()
    };
    let mut stream = docker.logs(cname, Some(opts));
    let mut buf = String::new();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(c) => buf.push_str(&String::from_utf8_lossy(c.as_ref())),
            Err(_) => break,
        }
    }
    if buf.trim().is_empty() {
        "(no logs)".to_string()
    } else {
        buf
    }
}

/// chown a path to the given uid/gid. Async wrapper around libc::chown
/// via spawn_blocking so we don't shell out for a single syscall.
async fn chown_path(path: &str, uid: u32, gid: u32) -> Result<(), AppsError> {
    let p = path.to_string();
    tokio::task::spawn_blocking(move || {
        let c_path = std::ffi::CString::new(p.as_str())
            .map_err(|e| AppsError::CommandFailed(format!("path contains NUL: {e}")))?;
        // SAFETY: c_path is a valid C string for the lifetime of the call;
        // uid/gid are passed by value; chown is async-signal-safe.
        let rc = unsafe { libc::chown(c_path.as_ptr(), uid, gid) };
        if rc != 0 {
            return Err(AppsError::CommandFailed(format!(
                "chown({p}, {uid}, {gid}): {}",
                std::io::Error::last_os_error()
            )));
        }
        Ok(())
    })
    .await
    .map_err(|e| AppsError::CommandFailed(format!("chown task join error: {e}")))?
}

// ── Reverse-proxy compatibility probe ───────────────────────────

/// Result of [`probe_proxy_compat`]. The probe answers a narrow question:
/// "if the user clicks the WebUI's `Open` button (which goes to
/// `/apps/<name>/` via Caddy), will their browser render the app or just
/// a blank page because the upstream's HTML emits absolute root-relative
/// asset paths?"
pub enum ProxyCompat {
    /// The probed HTML doesn't reference absolute root-path assets, or
    /// it does and a sampled asset's Content-Type matches what the
    /// browser would expect. Ingress works.
    Ok,
    /// The HTML references an absolute root-path asset (e.g.
    /// `/assets/index.js`) that, fetched through the proxy, comes back
    /// as `text/html` — the signature of the NASty WebUI SPA fallback
    /// catching what the upstream expected to be a JS/CSS/image asset.
    /// The browser refuses to execute HTML as a JS module and the page
    /// renders blank. Caught with haze, whose HTML is full of absolute
    /// asset paths and which has no `--base-path`-style config.
    Broken {
        /// One example absolute path the upstream's HTML emitted that
        /// the proxy returned as HTML. Shown to the user as a hint
        /// (e.g. `/assets/index-Xy.js`).
        sample_path: String,
        /// Content-Type the proxy actually returned for that path.
        /// Usually `text/html; charset=utf-8`.
        content_type: String,
    },
    /// Probe didn't reach a usable answer — container slow to respond,
    /// non-HTML root, network error inside Caddy. Don't touch ingress
    /// either way (silence is safer than guessing).
    Unknown,
}

impl ProxyCompat {
    /// Returns the human-readable reason when this is `Broken`. Used by
    /// install() to persist the reason into the manifest and surface
    /// it in the apps list as a "direct-port only" hint.
    pub fn broken_reason(&self) -> Option<String> {
        match self {
            ProxyCompat::Broken {
                sample_path,
                content_type,
            } => Some(format!(
                "app emits absolute root-path assets that don't route through \
                 /apps/<name>/ (sample: {sample_path} returned {content_type})"
            )),
            _ => None,
        }
    }
}

/// Probe whether path-prefix reverse proxying actually works for an app.
///
/// Algorithm:
///   1. Fetch `https://127.0.0.1/apps/<name>/` (the route that Caddy just
///      learned about) with up to 3 retries — the container may still be
///      initialising. Cert validation is off because the appliance's TLS
///      cert is self-signed on first boot.
///   2. Find an absolute-path asset reference in the returned HTML that
///      isn't already under `/apps/<name>/`. Static `href=` / `src=`
///      attributes only; that's good enough to catch the haze-class
///      case where every CSS/JS/icon URL starts with a bare slash.
///   3. Re-fetch that asset through the proxy. If the response's
///      Content-Type is `text/html`, NASty's WebUI SPA fallback caught
///      the request instead of the upstream — the page will render
///      blank in a real browser, so report `Broken`.
///
/// Probing on `127.0.0.1` rather than the LAN IP avoids depending on
/// hostname resolution, and keeps the request inside the box where
/// Caddy is guaranteed to be reachable.
async fn probe_proxy_compat(app_name: &str) -> ProxyCompat {
    let client = match reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(std::time::Duration::from_secs(5))
        // We follow up to one redirect — Caddy issues 301 http→https
        // when probing the bare HTTP port, but we go straight to https
        // below so this is mostly defensive.
        .redirect(reqwest::redirect::Policy::limited(2))
        .build()
    {
        Ok(c) => c,
        Err(_) => return ProxyCompat::Unknown,
    };

    let root_url = format!("https://127.0.0.1/apps/{app_name}/");
    let prefix = format!("/apps/{app_name}/");

    let mut html: Option<String> = None;
    for _ in 0..3 {
        let resp = match client.get(&root_url).send().await {
            Ok(r) => r,
            Err(_) => {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        };
        if !resp.status().is_success() {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            continue;
        }
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if !content_type.starts_with("text/html") {
            // Non-HTML root: the app is an API or an asset server, not
            // a browser-target SPA. Nothing for us to validate.
            return ProxyCompat::Ok;
        }
        match resp.text().await {
            Ok(body) => {
                html = Some(body);
                break;
            }
            Err(_) => continue,
        }
    }
    let Some(html) = html else {
        return ProxyCompat::Unknown;
    };

    let Some(asset_path) = find_absolute_asset_path(&html, &prefix) else {
        return ProxyCompat::Ok;
    };

    let asset_url = format!("https://127.0.0.1{asset_path}");
    let asset_resp = match client.get(&asset_url).send().await {
        Ok(r) => r,
        Err(_) => return ProxyCompat::Unknown,
    };
    let content_type = asset_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if content_type.starts_with("text/html") {
        ProxyCompat::Broken {
            sample_path: asset_path,
            content_type,
        }
    } else {
        ProxyCompat::Ok
    }
}

/// Scan HTML for `href="/…"` and `src="/…"` attributes referring to
/// absolute paths from the domain root, and return the first one that
/// doesn't already live under `prefix`. Intentionally a hand-rolled scan
/// rather than a full HTML parser — we only need to find one example to
/// then verify dynamically, and adding `scraper`/`html5ever` for this
/// would dwarf the rest of the function.
fn find_absolute_asset_path(html: &str, prefix: &str) -> Option<String> {
    for attr in ["href=", "src="] {
        let mut idx = 0;
        while let Some(pos) = html[idx..].find(attr) {
            let abs = idx + pos + attr.len();
            let bytes = html.as_bytes();
            if abs >= bytes.len() {
                break;
            }
            let quote = bytes[abs];
            if quote != b'"' && quote != b'\'' {
                idx = abs;
                continue;
            }
            let value_start = abs + 1;
            let end_rel = match html[value_start..].find(quote as char) {
                Some(e) => e,
                None => break,
            };
            let value = &html[value_start..value_start + end_rel];
            idx = value_start + end_rel + 1;
            // Skip protocol-relative URLs, fragment-only, or non-absolute
            // paths — only `/foo` style references are the failure mode
            // we're hunting.
            if !value.starts_with('/') || value.starts_with("//") {
                continue;
            }
            // Drop query and fragment before comparing — `?v=1` and `#x`
            // wouldn't change which file the proxy serves.
            let path: &str = value.split(['?', '#']).next().unwrap_or(value);
            if path.starts_with(prefix) {
                continue;
            }
            return Some(path.to_string());
        }
    }
    None
}

/// Persist a `proxy_disabled_reason` into the per-app manifest JSON so
/// the apps list can surface it later as a "direct-port only" badge.
/// Read-modify-write of `/var/lib/nasty/apps/<name>.json` — the file is
/// already written at install time with the rest of the manifest, so
/// we re-read, splice in the new field, and re-write.
async fn save_proxy_disabled_reason(app_name: &str, reason: &str) -> Result<(), AppsError> {
    let _guard = APP_MANIFEST_MUTATIONS.lock().await;
    let manifest_path = format!("{}/{}.json", COMPOSE_DIR, app_name);
    let mut manifest: serde_json::Value = match tokio::fs::read_to_string(&manifest_path).await {
        Ok(s) => serde_json::from_str(&s)
            .map_err(|e| AppsError::CommandFailed(format!("manifest parse: {e}")))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(AppsError::CommandFailed(format!("manifest read: {e}"))),
    };
    let map = match manifest.as_object_mut() {
        Some(m) => m,
        None => return Err(AppsError::CommandFailed("manifest not an object".into())),
    };
    map.insert(
        "proxy_disabled_reason".to_string(),
        serde_json::Value::String(reason.to_string()),
    );
    tokio::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .await
    .map_err(|e| AppsError::CommandFailed(format!("manifest write: {e}")))?;
    Ok(())
}

/// Drop the `proxy_disabled_reason` field from an app's manifest.
/// Called when the operator moves the app to subdomain mode — the
/// recorded reason describes a path-prefix-mode failure that doesn't
/// apply to subdomain mode, so the verdict is stale. Idempotent: if
/// the manifest doesn't exist or the field isn't set, returns Ok.
async fn clear_proxy_disabled_reason(app_name: &str) -> Result<(), AppsError> {
    let _guard = APP_MANIFEST_MUTATIONS.lock().await;
    let manifest_path = format!("{}/{}.json", COMPOSE_DIR, app_name);
    let mut manifest: serde_json::Value = match tokio::fs::read_to_string(&manifest_path).await {
        Ok(s) => serde_json::from_str(&s)
            .map_err(|e| AppsError::CommandFailed(format!("manifest parse: {e}")))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(AppsError::CommandFailed(format!("manifest read: {e}"))),
    };
    let Some(map) = manifest.as_object_mut() else {
        return Ok(());
    };
    if map.remove("proxy_disabled_reason").is_none() {
        return Ok(());
    }
    tokio::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .await
    .map_err(|e| AppsError::CommandFailed(format!("manifest write: {e}")))?;
    Ok(())
}

/// Read `proxy_disabled_reason` from an app's manifest. Returns `None`
/// when the manifest is missing, unparseable, or simply has no such
/// field — all of which are the "no hint to surface" cases for the
/// WebUI. Errors don't bubble up; the apps list is best-effort here.
async fn load_proxy_disabled_reason(app_name: &str) -> Option<String> {
    let manifest_path = format!("{}/{}.json", COMPOSE_DIR, app_name);
    let content = tokio::fs::read_to_string(&manifest_path).await.ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&content).ok()?;
    parsed
        .get("proxy_disabled_reason")?
        .as_str()
        .map(String::from)
}

/// Merge the base app-manifest fields into whatever the manifest already
/// holds, preserving every other engine-managed key (`ingress_subdomain`,
/// `startup_*`, …). `proxy_disabled_reason` is the one exception: it's
/// re-derived by the post-install proxy-compat probe, so it's reset here
/// (exactly as the previous full-overwrite did implicitly) to avoid a
/// now-fixed app keeping a stale "direct-port only" hint.
///
/// Pure so the splice is unit-testable; the IO wrapper is
/// [`save_app_manifest_base`].
fn splice_manifest_base(
    manifest: serde_json::Value,
    name: &str,
    image: &str,
    allow_unsafe: bool,
    registry_credential_ids: &[String],
) -> serde_json::Value {
    let mut map = match manifest {
        serde_json::Value::Object(m) => m,
        // Missing/corrupt manifest — start a fresh object rather than
        // propagate garbage.
        _ => serde_json::Map::new(),
    };
    map.insert("name".into(), name.into());
    map.insert("image".into(), image.into());
    map.insert("kind".into(), "simple".into());
    map.insert("allow_unsafe".into(), allow_unsafe.into());
    if registry_credential_ids.is_empty() {
        map.remove("registry_credential_ids");
    } else {
        map.insert(
            "registry_credential_ids".into(),
            serde_json::to_value(registry_credential_ids).expect("string array serializes"),
        );
    }
    map.remove("proxy_disabled_reason");
    serde_json::Value::Object(map)
}

/// Persist the base app-manifest fields for a simple app, preserving the
/// other engine-managed keys. Read-modify-write (mirrors
/// [`save_startup_config`]) so a reinstall via `apps.update` / pull no
/// longer clobbers `ingress_subdomain` or `startup_*`. Best-effort: the
/// manifest only exists so the app is listable while Docker is down, so a
/// write failure is logged, not fatal to the install.
async fn save_app_manifest_base(
    name: &str,
    image: &str,
    allow_unsafe: bool,
    registry_credential_ids: &[String],
) -> Result<(), AppsError> {
    let _guard = APP_MANIFEST_MUTATIONS.lock().await;
    let manifest_path = format!("{}/{}.json", COMPOSE_DIR, name);
    let existing = match tokio::fs::read_to_string(&manifest_path).await {
        Ok(s) => serde_json::from_str(&s).unwrap_or_else(|_| serde_json::json!({})),
        Err(_) => serde_json::json!({}),
    };
    let manifest =
        splice_manifest_base(existing, name, image, allow_unsafe, registry_credential_ids);
    tokio::fs::create_dir_all(COMPOSE_DIR).await?;
    tokio::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).expect("JSON value serializes"),
    )
    .await
    .map_err(|error| AppsError::CommandFailed(format!("manifest write: {error}")))
}

/// Persist (or clear) the per-app `ingress_subdomain` in the manifest.
/// Pass `Some(host)` to record subdomain mode, `None` to drop the field
/// entirely (used by `ingress_remove` so the next tenant of the same
/// name doesn't inherit a stale subdomain). Mirrors
/// `save_proxy_disabled_reason` — read-modify-write of the same JSON.
async fn save_ingress_subdomain(app_name: &str, subdomain: Option<&str>) -> Result<(), AppsError> {
    let _guard = APP_MANIFEST_MUTATIONS.lock().await;
    let manifest_path = format!("{}/{}.json", COMPOSE_DIR, app_name);
    let mut manifest: serde_json::Value = match tokio::fs::read_to_string(&manifest_path).await {
        Ok(s) => serde_json::from_str(&s)
            .map_err(|e| AppsError::CommandFailed(format!("manifest parse: {e}")))?,
        // Compose apps don't have a flat manifest (their storage lives
        // under `<COMPOSE_DIR>/<name>/docker-compose.yml`), but we
        // still need a place to persist their ingress_subdomain so it
        // survives a reboot — without that, set_app_route puts the
        // host-match route in Caddy and `compute_desired_routes` then
        // forgets the choice on restart (the "subdomain ingress
        // reverts on reboot" half of #247 for compose apps). Create
        // a stub `<name>.json` next to the compose dir to hold the
        // field; the on-remove path (lib.rs ~2015) already deletes
        // it, so no leak. Mirrors how `save_proxy_disabled_reason`
        // handles the same NotFound case.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(AppsError::CommandFailed(format!("manifest read: {e}"))),
    };
    let map = match manifest.as_object_mut() {
        Some(m) => m,
        None => return Err(AppsError::CommandFailed("manifest not an object".into())),
    };
    match subdomain {
        Some(s) => {
            map.insert(
                "ingress_subdomain".to_string(),
                serde_json::Value::String(s.to_string()),
            );
        }
        None => {
            map.remove("ingress_subdomain");
        }
    }
    tokio::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .await
    .map_err(|e| AppsError::CommandFailed(format!("manifest write: {e}")))?;
    Ok(())
}

/// Read `ingress_subdomain` from an app's manifest. Returns `None` when
/// the manifest is missing, unparseable, has no such field, or carries
/// an empty string — same "best-effort, default to path-prefix" failure
/// mode the rest of the apps list reconcile uses.
async fn load_ingress_subdomain(app_name: &str) -> Option<String> {
    let manifest_path = format!("{}/{}.json", COMPOSE_DIR, app_name);
    let content = tokio::fs::read_to_string(&manifest_path).await.ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&content).ok()?;
    parsed
        .get("ingress_subdomain")?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Persist (or clear) the operator-chosen ingress upstream port in the
/// manifest. Mirrors `save_ingress_subdomain` — read-modify-write so the
/// reconcile path rebuilds the same upstream rather than re-deriving the
/// lowest TCP port (which is wrong for multi-port apps: a game server
/// exposing 2300-2399 + 8080 would otherwise have its ingress proxy 2300
/// instead of the 8080 HTTP port).
async fn save_ingress_host_port(app_name: &str, host_port: Option<u16>) -> Result<(), AppsError> {
    let _guard = APP_MANIFEST_MUTATIONS.lock().await;
    let manifest_path = format!("{}/{}.json", COMPOSE_DIR, app_name);
    let mut manifest: serde_json::Value = match tokio::fs::read_to_string(&manifest_path).await {
        Ok(s) => serde_json::from_str(&s)
            .map_err(|e| AppsError::CommandFailed(format!("manifest parse: {e}")))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(AppsError::CommandFailed(format!("manifest read: {e}"))),
    };
    let map = match manifest.as_object_mut() {
        Some(m) => m,
        None => return Err(AppsError::CommandFailed("manifest not an object".into())),
    };
    match host_port {
        Some(p) => {
            map.insert("ingress_host_port".to_string(), serde_json::Value::from(p));
        }
        None => {
            map.remove("ingress_host_port");
        }
    }
    tokio::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .await
    .map_err(|e| AppsError::CommandFailed(format!("manifest write: {e}")))?;
    Ok(())
}

/// Read the persisted ingress upstream port, if the operator pinned one.
async fn load_ingress_host_port(app_name: &str) -> Option<u16> {
    let manifest_path = format!("{}/{}.json", COMPOSE_DIR, app_name);
    let content = tokio::fs::read_to_string(&manifest_path).await.ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&content).ok()?;
    parsed
        .get("ingress_host_port")?
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
}

async fn save_registry_credential_ids(
    app_name: &str,
    credential_ids: &[String],
) -> Result<(), AppsError> {
    let _guard = APP_MANIFEST_MUTATIONS.lock().await;
    let manifest_path = format!("{}/{}.json", COMPOSE_DIR, app_name);
    let mut manifest: serde_json::Value = match tokio::fs::read_to_string(&manifest_path).await {
        Ok(content) => serde_json::from_str(&content)
            .map_err(|error| AppsError::CommandFailed(format!("manifest parse: {error}")))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(error) => {
            return Err(AppsError::CommandFailed(format!("manifest read: {error}")));
        }
    };
    let map = manifest
        .as_object_mut()
        .ok_or_else(|| AppsError::CommandFailed("manifest not an object".into()))?;
    if credential_ids.is_empty() {
        map.remove("registry_credential_ids");
    } else {
        map.insert(
            "registry_credential_ids".into(),
            serde_json::to_value(credential_ids).expect("string array serializes"),
        );
    }
    let directory = Path::new(COMPOSE_DIR);
    tokio::fs::create_dir_all(directory).await?;
    let temp = directory.join(format!(
        ".{app_name}.registry-credentials.{}.tmp",
        uuid::Uuid::new_v4()
    ));
    let content = serde_json::to_vec_pretty(&manifest).expect("JSON value serializes");
    let result = async {
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true).mode(0o600);
        let mut file = options.open(&temp).await?;
        file.write_all(&content).await?;
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(&temp, &manifest_path).await?;
        tokio::fs::File::open(directory).await?.sync_all().await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    result.map_err(AppsError::Io)
}

async fn load_registry_credential_ids(app_name: &str) -> Vec<String> {
    load_registry_credential_ids_strict(app_name)
        .await
        .unwrap_or_default()
}

async fn load_registry_credential_ids_strict(app_name: &str) -> Result<Vec<String>, AppsError> {
    let _guard = APP_MANIFEST_MUTATIONS.lock().await;
    let path = format!("{}/{}.json", COMPOSE_DIR, app_name);
    let content = match tokio::fs::read_to_string(&path).await {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(AppsError::Io(error)),
    };
    let manifest = serde_json::from_str::<serde_json::Value>(&content)
        .map_err(|error| AppsError::CommandFailed(format!("parse app metadata {path}: {error}")))?;
    Ok(manifest
        .get("registry_credential_ids")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_string)
        .collect())
}

fn parse_ingress_preferences(
    manifest: &serde_json::Value,
) -> Result<(Option<String>, Option<u16>), AppsError> {
    let map = manifest
        .as_object()
        .ok_or_else(|| AppsError::CommandFailed("manifest is not an object".into()))?;
    let subdomain = match map.get("ingress_subdomain") {
        Some(serde_json::Value::String(value)) => {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_string())
        }
        Some(_) => {
            return Err(AppsError::CommandFailed(
                "manifest ingress_subdomain is not a string".into(),
            ));
        }
        None => None,
    };
    let host_port = match map.get("ingress_host_port") {
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|value| u16::try_from(value).ok())
                .ok_or_else(|| {
                    AppsError::CommandFailed(
                        "manifest ingress_host_port is not a valid port".into(),
                    )
                })?,
        ),
        None => None,
    };
    Ok((subdomain, host_port))
}

/// Load ingress preferences without treating unreadable state as path mode.
/// Compose updates use this strict path so corrupt metadata cannot silently
/// erase an existing custom hostname.
async fn load_ingress_preferences_strict(
    app_name: &str,
) -> Result<(Option<String>, Option<u16>), AppsError> {
    let manifest_path = format!("{}/{}.json", COMPOSE_DIR, app_name);
    let content = match tokio::fs::read_to_string(&manifest_path).await {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((None, None)),
        Err(error) => {
            return Err(AppsError::CommandFailed(format!(
                "manifest read failed: {error}"
            )));
        }
    };
    let manifest = serde_json::from_str(&content)
        .map_err(|error| AppsError::CommandFailed(format!("manifest parse failed: {error}")))?;
    parse_ingress_preferences(&manifest)
}

/// Decide which published TCP port ingress should forward to. A valid request
/// wins, followed by the persisted operator choice, then the first TCP port.
fn resolve_ingress_port(
    requested: Option<u16>,
    pinned: Option<u16>,
    ports: &[MappedPort],
) -> Option<u16> {
    for candidate in [requested, pinned].into_iter().flatten() {
        if ports
            .iter()
            .any(|port| port.host_port == candidate && port.protocol.eq_ignore_ascii_case("tcp"))
        {
            return Some(candidate);
        }
    }
    ports
        .iter()
        .find(|p| p.protocol.eq_ignore_ascii_case("tcp"))
        .map(|p| p.host_port)
}

/// The port the startup reconcile routes an app to. Like
/// [`resolve_ingress_port`] with no request, except that a pinned port is
/// kept when Docker reports no ports at all for the container: a stopped,
/// created or restarting container has an empty `Ports` list, and dropping its
/// route then left it missing until the next engine restart (#1135). A running
/// container's live ports still decide, exactly as before: a pin that is not
/// among them falls back to the first live TCP port.
fn reconcile_ingress_port(pinned: Option<u16>, ports: &[MappedPort]) -> Option<u16> {
    if ports.is_empty() {
        return pinned;
    }
    resolve_ingress_port(None, pinned, ports)
}

/// Routes in `desired` that Caddy does not have at all, by name.
fn missing_app_routes<'a>(desired: &'a [AppRoute], existing: &[AppRoute]) -> Vec<&'a AppRoute> {
    desired
        .iter()
        .filter(|route| !existing.iter().any(|have| have.name == route.name))
        .collect()
}

/// Decide which subdomain a (re)install should apply. An explicit, non-empty
/// `requested` value wins; otherwise fall back to `existing` (what the
/// manifest already had) so an update that omits the field preserves the
/// ingress instead of dropping it. A fresh install has no existing manifest
/// ⇒ `None` ⇒ path-prefix mode. To *clear* a subdomain, use the dedicated
/// ingress-remove path, not an empty Edit field.
fn resolve_ingress_subdomain(requested: Option<&str>, existing: Option<String>) -> Option<String> {
    match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(s.to_string()),
        None => existing,
    }
}

// ── Compose stack startup ordering (#437) ──────────────────────────────
// Opt-in: enrolled stacks are brought up by the engine in a defined order
// with a settle delay after each, and get `restart: "no"` (via a generated
// compose override) so Docker doesn't race the engine at boot.

/// Filename of the engine-generated compose override (sits next to the
/// user's `docker-compose.yml`, layered on with a second `-f`).
const STARTUP_OVERRIDE_FILE: &str = "nasty-startup-override.yml";
/// Upper bound on a per-stack settle delay. Guards against a pathological
/// value (the ordered startup runs in a background task, but a sane cap
/// keeps the sequence from stalling indefinitely).
const MAX_STARTUP_DELAY_SECS: u32 = 300;

/// Per-stack startup configuration, persisted in the app's sidecar manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct StartupConfig {
    /// NASty owns this stack's boot startup (order + delay + restart:no).
    managed: bool,
    /// Position in the ordered boot sequence (ascending; ties broken by name).
    order: u32,
    /// Seconds to wait after this stack is up before starting the next.
    delay_secs: u32,
}

/// Persist the startup config into the per-app manifest JSON. Read-modify-
/// write, splicing only our keys — mirrors `save_ingress_subdomain` so other
/// fields (ingress_subdomain, proxy_disabled_reason) survive untouched.
async fn save_startup_config(app_name: &str, cfg: StartupConfig) -> Result<(), AppsError> {
    let _guard = APP_MANIFEST_MUTATIONS.lock().await;
    let manifest_path = format!("{}/{}.json", COMPOSE_DIR, app_name);
    let mut manifest: serde_json::Value = match tokio::fs::read_to_string(&manifest_path).await {
        Ok(s) => serde_json::from_str(&s)
            .map_err(|e| AppsError::CommandFailed(format!("manifest parse: {e}")))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(AppsError::CommandFailed(format!("manifest read: {e}"))),
    };
    let map = match manifest.as_object_mut() {
        Some(m) => m,
        None => return Err(AppsError::CommandFailed("manifest not an object".into())),
    };
    map.insert(
        "startup_managed".to_string(),
        serde_json::Value::Bool(cfg.managed),
    );
    map.insert(
        "startup_order".to_string(),
        serde_json::Value::from(cfg.order),
    );
    map.insert(
        "startup_delay_secs".to_string(),
        serde_json::Value::from(cfg.delay_secs.min(MAX_STARTUP_DELAY_SECS)),
    );
    tokio::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .await
    .map_err(|e| AppsError::CommandFailed(format!("manifest write: {e}")))?;
    Ok(())
}

/// Read the startup config from an app's manifest. Best-effort: a missing /
/// unparseable manifest or absent fields yield the default (unmanaged).
async fn load_startup_config(app_name: &str) -> StartupConfig {
    let manifest_path = format!("{}/{}.json", COMPOSE_DIR, app_name);
    let Ok(content) = tokio::fs::read_to_string(&manifest_path).await else {
        return StartupConfig::default();
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&content) else {
        return StartupConfig::default();
    };
    StartupConfig {
        managed: parsed
            .get("startup_managed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        order: parsed
            .get("startup_order")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32,
        delay_secs: (parsed
            .get("startup_delay_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32)
            .min(MAX_STARTUP_DELAY_SECS),
    }
}

fn startup_override_path(app_name: &str) -> String {
    format!("{COMPOSE_DIR}/{app_name}/{STARTUP_OVERRIDE_FILE}")
}

/// Render a compose override that pins every service to `restart: "no"`, so
/// Docker won't auto-start the stack at boot (the engine drives it instead).
fn render_startup_override(services: &[String]) -> String {
    let mut yml =
        String::from("# Managed by NASty — startup ordering (#437). Do not edit.\nservices:\n");
    for svc in services {
        // Service names from `compose config --services` are already valid
        // compose identifiers; quote defensively.
        yml.push_str(&format!("  \"{svc}\":\n    restart: \"no\"\n"));
    }
    yml
}

/// Service names declared in a stack's compose file, via
/// `docker compose config --services` (avoids parsing YAML ourselves).
async fn compose_service_names(compose_path: &str) -> Result<Vec<String>, AppsError> {
    let output = Command::new("docker")
        .args(["compose", "-f", compose_path, "config", "--services"])
        .output()
        .await
        .map_err(|e| AppsError::CommandFailed(e.to_string()))?;
    if !output.status.success() {
        return Err(AppsError::DockerFailed(
            String::from_utf8_lossy(&output.stderr).to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect())
}

/// Write the startup override for a managed stack (restart: "no" per service).
async fn write_startup_override(app_name: &str) -> Result<(), AppsError> {
    let compose_path = format!("{COMPOSE_DIR}/{app_name}/docker-compose.yml");
    let services = compose_service_names(&compose_path).await?;
    let yml = render_startup_override(&services);
    tokio::fs::write(startup_override_path(app_name), yml)
        .await
        .map_err(|e| AppsError::CommandFailed(format!("override write: {e}")))?;
    Ok(())
}

/// Remove a stack's startup override (idempotent) so a later `compose up`
/// restores the YAML's own restart policy.
async fn remove_startup_override(app_name: &str) {
    if let Err(e) = tokio::fs::remove_file(startup_override_path(app_name)).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!("remove startup override for '{app_name}' failed: {e}");
    }
}

/// Marks where NASty's managed `.env` header ends and the operator's
/// pasted dotenv begins, so the two can be recombined on write and split
/// apart on read without the operator ever seeing NASty's bookkeeping.
const ENV_USER_MARKER: &str = "# >>> NASty: user-provided .env >>>";

/// Render the project `.env`: NASty's managed `COMPOSE_PROJECT_NAME`
/// header, followed by the operator's pasted dotenv (Immich/Nextcloud
/// style config) when present. Compose reads this file from the project
/// directory automatically — that's how the existing project-name line
/// already reaches it — so no invocation change is needed.
///
/// Public so the streaming deploy handler — which writes the compose
/// files itself rather than via `compose_install` — produces byte-
/// identical `.env` layout to what `compose_get`/[`extract_user_env`]
/// read back.
pub fn render_env_file(app_name: &str, user_env: Option<&str>) -> String {
    let mut out = format!("COMPOSE_PROJECT_NAME={app_name}\n");
    if let Some(user) = user_env {
        let user = user.trim();
        if !user.is_empty() {
            out.push_str(ENV_USER_MARKER);
            out.push('\n');
            out.push_str(user);
            out.push('\n');
        }
    }
    out
}

/// Recover just the operator's pasted dotenv from a rendered `.env`,
/// dropping NASty's managed header. `None` when no user content was
/// stored (the marker is absent).
fn extract_user_env(env_file: &str) -> Option<String> {
    let user = env_file.split_once(ENV_USER_MARKER)?.1.trim_matches('\n');
    (!user.is_empty()).then(|| user.to_string())
}

/// The `-f` args for a `docker compose` invocation: always the user's
/// compose file, plus the startup override when it exists (managed stacks).
/// Single source of truth so install/update/restore/set_startup agree.
pub fn compose_file_args(app_name: &str) -> Vec<String> {
    let yml = format!("{COMPOSE_DIR}/{app_name}/docker-compose.yml");
    let mut args = vec!["-f".to_string(), yml];
    let override_path = startup_override_path(app_name);
    if Path::new(&override_path).exists() {
        args.push("-f".to_string());
        args.push(override_path);
    }
    args
}

/// `docker compose up -d` for one stack, with the right `-f` set
/// (override included for managed stacks). Returns whether it succeeded;
/// `cmd::run` logs the underlying failure (program/args/stderr) so a stack
/// that won't come up is debuggable from the journal.
async fn compose_up_stack(app_name: &str) -> bool {
    let mut args = vec!["compose".to_string()];
    args.extend(compose_file_args(app_name));
    args.extend([
        "--project-name".to_string(),
        app_name.to_string(),
        "up".to_string(),
        "-d".to_string(),
        "--pull".to_string(),
        "never".to_string(),
        "--no-build".to_string(),
        "--remove-orphans".to_string(),
    ]);
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    matches!(nasty_common::cmd::run("docker", &arg_refs).await, Ok(o) if o.status.success())
}

/// Validate a subdomain hostname before we hand it to Caddy. RFC 1123-ish:
/// labels are 1–63 chars of `[A-Za-z0-9-]`, no leading/trailing hyphen,
/// dots between labels, total length ≤ 253. Reject anything else upfront
/// so the operator gets a clear error rather than a cryptic Caddy 4xx.
fn validate_subdomain(host: &str) -> Result<(), String> {
    if host.is_empty() {
        return Err("subdomain must not be empty".into());
    }
    if host.len() > 253 {
        return Err(format!("subdomain too long ({} > 253 chars)", host.len()));
    }
    // Require at least one dot — a single-label hostname (`jellyfin`)
    // would still route, but the cert story falls apart (no TLD = no
    // ACME) and it's almost certainly a user typo. Caddy itself will
    // serve them but the UX is bad enough that we'd rather reject and
    // surface a clear message.
    if !host.contains('.') {
        return Err(format!(
            "subdomain '{host}' must be a fully-qualified hostname (contain at least one dot)"
        ));
    }
    for label in host.split('.') {
        if label.is_empty() {
            return Err(format!("subdomain '{host}' has an empty label"));
        }
        if label.len() > 63 {
            return Err(format!(
                "subdomain '{host}' has a label longer than 63 chars: '{label}'"
            ));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(format!(
                "subdomain '{host}' label '{label}' may not start or end with '-'"
            ));
        }
        if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(format!(
                "subdomain '{host}' label '{label}' contains invalid characters \
                 (only A-Z, a-z, 0-9, '-' allowed)"
            ));
        }
    }
    Ok(())
}

// ── Types ───────────────────────────────────────────────────────

#[derive(Debug, Serialize, JsonSchema)]
pub struct AppsStatus {
    /// Whether the apps runtime is enabled.
    pub enabled: bool,
    /// Whether Docker is currently running and responsive.
    pub running: bool,
    /// Number of managed apps (running or stopped).
    pub app_count: usize,
    /// Total memory usage of managed containers in bytes.
    pub memory_bytes: Option<u64>,
    /// Path to the apps storage directory on bcachefs.
    pub storage_path: Option<String>,
    /// Whether the storage directory exists on disk.
    pub storage_ok: bool,
    /// Docker server version.
    pub docker_version: Option<String>,
    /// Docker disk usage: images + containers + volumes in bytes.
    pub disk_usage_bytes: Option<u64>,
    /// Real path behind the stable `/appdata` symlink (#436), e.g.
    /// `/fs/tank/appdata`. None until the appdata subvolume has been
    /// set up (next boot for installs that predate the feature).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appdata_path: Option<String>,
    /// Whether `/appdata` currently resolves to an existing directory.
    #[serde(default)]
    pub appdata_ok: bool,
}

/// Result of apps.prune — how much space was reclaimed.
#[derive(Debug, Serialize, JsonSchema)]
pub struct PruneResult {
    pub images_removed: usize,
    pub space_reclaimed_bytes: u64,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct EnableAppsRequest {
    /// Filesystem to store app data on.
    pub filesystem: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_path: Option<String>,
    /// Real path of the appdata subvolume that [`APPDATA_LINK`] points
    /// at (e.g. `/fs/tank/appdata`). None on installs that predate the
    /// feature — healed to the apps storage filesystem on next boot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appdata_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct App {
    /// App name (container name for simple, project name for compose).
    pub name: String,
    /// Container image (primary image for compose apps).
    pub image: String,
    /// Current status: "running", "stopped", "restarting", "created", "exited".
    pub status: String,
    /// ISO 8601 timestamp of when the container was created.
    pub created: String,
    /// App kind: "simple" or "compose".
    pub kind: String,
    /// Container instances expected from persisted configuration. Simple apps
    /// contain their app name; compose service names repeat for configured
    /// replicas, while services behind inactive profiles are excluded.
    #[serde(default)]
    pub expected_containers: Option<Vec<String>>,
    /// Individual containers (for compose apps with multiple services).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub containers: Vec<AppContainer>,
    /// Host ports mapped by this app.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<MappedPort>,
    /// True if the app was deployed with allow_unsafe — i.e. it has elevated
    /// privileges (caps, host devices, host namespaces, or bind mounts
    /// outside the standard sandbox). Surfaced as a badge in the WebUI.
    #[serde(default)]
    pub unsafe_mode: bool,
    /// Human-readable reason the reverse-proxy ingress was disabled for
    /// this app — set when the post-install probe detects that the
    /// upstream emits absolute root-path assets that path-prefix proxying
    /// can't route (haze-class apps). The WebUI hides the "Open" button
    /// when this is set and surfaces the text as a tooltip explaining
    /// why only the direct host-port link is offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_disabled_reason: Option<String>,
    /// Name of the NASty-managed Docker network this app is attached to,
    /// if any. The WebUI shows a badge and (for macvlan/ipvlan) suppresses
    /// the reverse-proxy "Open" link since the app is reached on its own IP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// The app's IP on that network, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_ip: Option<String>,
    /// Named registry credentials pinned to this app. IDs are opaque; secret
    /// material remains encrypted server-side and is never included here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub registry_credential_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ComposePullPolicy {
    Missing,
    Always,
    Refresh(TimeDelta),
    Skip,
}

impl ComposePullPolicy {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Always, _) | (_, Self::Always) => Self::Always,
            (Self::Refresh(left), Self::Refresh(right)) => Self::Refresh(left.min(right)),
            (refresh @ Self::Refresh(_), Self::Missing | Self::Skip)
            | (Self::Missing | Self::Skip, refresh @ Self::Refresh(_)) => refresh,
            (Self::Missing, _) | (_, Self::Missing) => Self::Missing,
            (Self::Skip, Self::Skip) => Self::Skip,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeImagePlan {
    /// All effective service images eligible for registry pulls.
    pub images: Vec<String>,
    /// Images due for an automatic pull under their Compose pull policy.
    pub pull_images: Vec<String>,
}

type ComposeInventory = (Vec<String>, Vec<String>, HashMap<String, ComposePullPolicy>);

fn parse_compose_duration(value: &str) -> Option<TimeDelta> {
    let bytes = value.as_bytes();
    let (negative, mut index) = match bytes.first() {
        Some(b'-') => (true, 1),
        Some(b'+') => (false, 1),
        _ => (false, 0),
    };
    if index == bytes.len() {
        return None;
    }
    if &value[index..] == "0" {
        return Some(TimeDelta::zero());
    }

    let limit = if negative {
        i64::MAX as i128 + 1
    } else {
        i64::MAX as i128
    };
    let mut total = 0i128;
    while index < bytes.len() {
        let whole_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        let whole_end = index;
        let mut fraction_start = index;
        let mut fraction_end = index;
        if index < bytes.len() && bytes[index] == b'.' {
            index += 1;
            fraction_start = index;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
            }
            fraction_end = index;
        }
        if whole_start == whole_end && fraction_start == fraction_end {
            return None;
        }

        let unit_start = index;
        while index < bytes.len() {
            let ch = value[index..].chars().next()?;
            if ch == '.' || ch.is_ascii_digit() {
                break;
            }
            index += ch.len_utf8();
        }
        if unit_start == index {
            return None;
        }
        let unit_nanos = match &value[unit_start..index] {
            "ns" => 1i128,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60 * 1_000_000_000,
            "h" => 60 * 60 * 1_000_000_000,
            "d" => 24 * 60 * 60 * 1_000_000_000,
            "w" => 7 * 24 * 60 * 60 * 1_000_000_000,
            _ => return None,
        };

        let whole = if whole_start == whole_end {
            0
        } else {
            value[whole_start..whole_end].parse::<i128>().ok()?
        };
        let mut segment = whole.checked_mul(unit_nanos)?;
        if fraction_start != fraction_end {
            let digits = &value[fraction_start..fraction_end];
            let precision = digits.len().min(18);
            let fraction = digits[..precision].parse::<i128>().ok()?;
            let scale = 10i128.checked_pow(u32::try_from(precision).ok()?)?;
            segment = segment.checked_add(fraction.checked_mul(unit_nanos)? / scale)?;
        }
        total = total.checked_add(segment)?;
        if total > limit {
            return None;
        }
    }

    let nanos = if negative {
        if total == i64::MAX as i128 + 1 {
            i64::MIN
        } else {
            -i64::try_from(total).ok()?
        }
    } else {
        i64::try_from(total).ok()?
    };
    Some(TimeDelta::nanoseconds(nanos))
}

fn parse_compose_pull_policy(value: Option<&str>) -> Option<ComposePullPolicy> {
    match value.unwrap_or("missing") {
        "always" => Some(ComposePullPolicy::Always),
        "missing" | "if_not_present" => Some(ComposePullPolicy::Missing),
        "never" | "build" => Some(ComposePullPolicy::Skip),
        "daily" => Some(ComposePullPolicy::Refresh(TimeDelta::days(1))),
        "weekly" => Some(ComposePullPolicy::Refresh(TimeDelta::weeks(1))),
        policy if policy.starts_with("every_") => {
            parse_compose_duration(&policy[6..]).map(ComposePullPolicy::Refresh)
        }
        _ => None,
    }
}

fn compose_pull_due(
    policy: ComposePullPolicy,
    image_present: bool,
    last_tag_time: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    match policy {
        ComposePullPolicy::Always => true,
        ComposePullPolicy::Missing => !image_present,
        ComposePullPolicy::Refresh(interval) => {
            !image_present
                || last_tag_time.is_none_or(|last_tag_time| now - last_tag_time > interval)
        }
        ComposePullPolicy::Skip => false,
    }
}

fn parse_compose_inventory(
    content: &str,
    active_services: Option<&std::collections::HashSet<String>>,
) -> Option<ComposeInventory> {
    let parsed = parse_compose_yaml(content).ok()?;
    let services = parsed.get("services")?.as_object()?;
    let is_active = |name: &str, service: &serde_json::Value| {
        active_services.map_or_else(
            || {
                !service
                    .get("profiles")
                    .and_then(|profiles| profiles.as_array())
                    .is_some_and(|profiles| !profiles.is_empty())
            },
            |active| active.contains(name),
        )
    };
    if services.iter().any(|(name, service)| {
        (active_services.is_none() || is_active(name, service))
            && parse_compose_pull_policy(
                service
                    .get("pull_policy")
                    .and_then(serde_json::Value::as_str),
            )
            .is_none()
    }) {
        return None;
    }
    let mut names = Vec::new();
    for (name, service) in services {
        if !is_active(name, service) {
            continue;
        }
        let replicas = service
            .get("scale")
            .and_then(|scale| scale.as_u64())
            .or_else(|| service.get("deploy")?.get("replicas")?.as_u64())
            .unwrap_or(1);
        for _ in 0..replicas {
            names.push(name.clone());
        }
    }
    names.sort();
    let mut images: Vec<String> = services
        .iter()
        // Static inventory retains profile-gated images for app metadata;
        // effective inventory receives Compose's active-service set and pulls
        // only what `compose up` can start.
        .filter(|(name, service)| active_services.is_none() || is_active(name, service))
        .filter(|(_, service)| {
            active_services.is_none()
                || service
                    .get("pull_policy")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|policy| !matches!(policy, "never" | "build"))
        })
        .filter_map(|(_, service)| service.get("image")?.as_str().map(String::from))
        .collect();
    images.sort();
    images.dedup();
    let mut pull_policies: HashMap<String, ComposePullPolicy> = HashMap::new();
    for (name, service) in services {
        if active_services.is_some() && !is_active(name, service) {
            continue;
        }
        let Some(image) = service.get("image").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let policy = parse_compose_pull_policy(
            service
                .get("pull_policy")
                .and_then(serde_json::Value::as_str),
        )?;
        pull_policies
            .entry(image.to_string())
            .and_modify(|current| *current = current.merge(policy))
            .or_insert(policy);
    }
    pull_policies.retain(|_, policy| *policy != ComposePullPolicy::Skip);
    Some((names, images, pull_policies))
}

async fn compose_config_output(
    compose_path: &std::path::Path,
    env_path: Option<&std::path::Path>,
    args: &[&str],
) -> Result<String, AppsError> {
    let path = compose_path.to_string_lossy();
    let mut command = Command::new("docker");
    command.arg("compose");
    if let Some(env_path) = env_path {
        command.arg("--env-file").arg(env_path);
    }
    command.args(["-f", path.as_ref(), "config"]);
    command.args(args);
    if let Some(parent) = compose_path.parent() {
        command.current_dir(parent);
    }
    let output = command
        .output()
        .await
        .map_err(|error| AppsError::CommandFailed(error.to_string()))?;
    if !output.status.success() {
        return Err(AppsError::DockerFailed(
            String::from_utf8_lossy(&output.stderr).to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn effective_compose_inventory(
    compose_path: &std::path::Path,
    env_path: Option<&std::path::Path>,
) -> Result<ComposeInventory, AppsError> {
    let (config, services) = tokio::try_join!(
        compose_config_output(compose_path, env_path, &["--format", "json"]),
        compose_config_output(compose_path, env_path, &["--services"]),
    )?;
    let active_services = services
        .lines()
        .map(str::trim)
        .filter(|service| !service.is_empty())
        .map(String::from)
        .collect();
    parse_compose_inventory(&config, Some(&active_services)).ok_or_else(|| {
        AppsError::CommandFailed(format!(
            "parse effective compose inventory for {}",
            compose_path.display()
        ))
    })
}

/// How long a cached compose inventory may be served without asking
/// `docker compose config` again, even when the stack fingerprint is
/// unchanged. Bounds staleness from inputs the fingerprint cannot see
/// (an `include:` or `env_file:` outside the stack directory).
const INVENTORY_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// (file name, modified time, size) of every regular file directly in a
/// compose stack directory: the compose file, `.env`, override files and
/// any `env_file:` kept next to them.
type StackFingerprint = Vec<(std::ffi::OsString, std::time::SystemTime, u64)>;

struct CachedInventory {
    fingerprint: StackFingerprint,
    computed_at: std::time::Instant,
    inventory: ComposeInventory,
}

/// Effective inventories of installed compose stacks, for the read-only
/// listing paths (#1122). `apps.list` is polled every few seconds; running
/// two `docker compose config` processes per stack on each poll made the
/// Apps page slow with a few dozen stacks. Deploy, update and pull still
/// call `effective_compose_inventory` directly.
static INVENTORY_CACHE: std::sync::LazyLock<
    std::sync::Mutex<HashMap<std::path::PathBuf, CachedInventory>>,
> = std::sync::LazyLock::new(Default::default);

async fn stack_fingerprint(dir: &std::path::Path) -> std::io::Result<StackFingerprint> {
    let mut out = Vec::new();
    let mut entries = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let meta = entry.metadata().await?;
        if meta.is_file() {
            out.push((entry.file_name(), meta.modified()?, meta.len()));
        }
    }
    out.sort();
    Ok(out)
}

/// `effective_compose_inventory` for an installed stack, served from
/// `INVENTORY_CACHE` while no file in the stack directory has changed and
/// the entry is younger than `INVENTORY_CACHE_TTL`. Failures are never
/// cached, so a broken stack is retried (and reported) on every call.
async fn cached_compose_inventory(
    compose_path: &std::path::Path,
) -> Result<ComposeInventory, AppsError> {
    let Some(dir) = compose_path.parent() else {
        return effective_compose_inventory(compose_path, None).await;
    };
    let fingerprint = match stack_fingerprint(dir).await {
        Ok(fingerprint) => fingerprint,
        Err(_) => return effective_compose_inventory(compose_path, None).await,
    };
    {
        let cache = INVENTORY_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = cache.get(compose_path)
            && hit.fingerprint == fingerprint
            && hit.computed_at.elapsed() < INVENTORY_CACHE_TTL
        {
            return Ok(hit.inventory.clone());
        }
    }
    let inventory = effective_compose_inventory(compose_path, None).await?;
    INVENTORY_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            compose_path.to_path_buf(),
            CachedInventory {
                fingerprint,
                computed_at: std::time::Instant::now(),
                inventory: inventory.clone(),
            },
        );
    Ok(inventory)
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AppContainer {
    /// Service name (compose service or container name).
    pub name: String,
    /// Docker container ID (short).
    pub container_id: String,
    /// Container image.
    pub image: String,
    /// Container status.
    pub status: String,
}

/// Aggregated live resource usage for a NASty-managed app. For compose
/// apps with multiple containers the per-container values are summed,
/// matching the rest of the WebUI which treats compose apps as a single
/// unit.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AppStats {
    /// App name. Matches the `name` of an entry in `apps.list`.
    pub name: String,
    /// CPU percentage averaged over the Docker stats sample window
    /// (Docker stats CLI semantics — capped only by num-CPUs * 100).
    pub cpu_percent: f64,
    /// Memory in use, with page cache / inactive-file subtracted to
    /// match `docker stats`. Sum across compose containers.
    pub memory_bytes: u64,
    /// Memory limit reported by cgroup. Equals total host memory when
    /// no explicit limit is set; the WebUI decides what to render when
    /// the value matches host memory.
    pub memory_limit_bytes: u64,
    /// Total bytes received across all container interfaces.
    pub net_rx_bytes: u64,
    /// Total bytes transmitted across all container interfaces.
    pub net_tx_bytes: u64,
    /// Cumulative block-device bytes read (cgroup v2 io_service_bytes).
    pub block_read_bytes: u64,
    /// Cumulative block-device bytes written.
    pub block_write_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct MappedPort {
    /// Host port.
    pub host_port: u16,
    /// Container port.
    pub container_port: u16,
    /// Protocol (tcp/udp).
    pub protocol: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AppConfig {
    pub name: String,
    pub image: String,
    pub ports: Vec<AppPort>,
    pub env: Vec<AppEnv>,
    pub volumes: Vec<AppVolume>,
    pub cpu_limit: Option<String>,
    pub memory_limit: Option<String>,
    /// Whether the app was deployed with allow_unsafe (read from container label).
    #[serde(default)]
    pub allow_unsafe: bool,
    /// NASty-managed Docker network the app is attached to (from label).
    /// Round-tripped through Edit/pull so a reinstall keeps the attachment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// The static IP requested at install (from label), if any. Distinct
    /// from a live auto-assigned address — re-applied verbatim on reinstall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_ip: Option<String>,
    /// The app's subdomain-ingress hostname, if any (from the manifest).
    /// Round-tripped through Edit so changing other fields and saving
    /// preserves the ingress instead of silently dropping it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subdomain: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub registry_credential_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ImageInspectResult {
    pub ports: Vec<AppPort>,
    /// Bind-mount paths the image declares via `VOLUME` in its Dockerfile.
    /// The WebUI installer prefills these as Volume rows so the user
    /// doesn't have to know that e.g. ghcr.io/consi/haze needs
    /// `/var/lib/haze` to be persistent for SQLite to work.
    #[serde(default)]
    pub volumes: Vec<AppVolume>,
    /// Image's runtime user as declared in `Config.User`. May be numeric
    /// (`1000` / `1000:1000`) or named (`nonroot:nonroot`). The WebUI
    /// surfaces this so the user knows the host volume dirs will be
    /// chowned to that identity by the install pipeline. `None` = root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Known recipe for configuring this image to serve under
    /// `/apps/<name>/` behind NASty's path-prefix reverse proxy. When
    /// present, the WebUI offers an "Apply" button that appends the
    /// recipe's env entries to the form (the user can still edit them).
    /// Catches apps that *could* run behind a sub-path but only with
    /// specific env vars set — e.g. Grafana needs `GF_SERVER_ROOT_URL`
    /// plus `GF_SERVER_SERVE_FROM_SUB_PATH=true`; without those, our
    /// post-install probe would (correctly) disable ingress and the
    /// user would only see the direct-port link, even though a one-line
    /// env change would have made the proxy work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subpath_recipe: Option<SubPathRecipe>,
}

/// A small curated mapping of "set these env vars to make this image
/// serve under `/apps/<name>/`". Hand-curated rather than heuristic —
/// the value formats differ wildly across apps (Grafana takes a URL
/// with `%(protocol)s`/`%(domain)s` placeholders; Vaultwarden takes a
/// bare full URL; etc.) so guessing risks setting something that breaks
/// the app in non-obvious ways. The WebUI shows the recipe behind an
/// opt-in button so the user always confirms before it's applied.
///
/// Templates: `{name}` is substituted with the App Name field on the
/// engine side; `{host}` and `{scheme}` are substituted in the WebUI
/// from `window.location` (the engine can't know which IP/hostname the
/// user reaches NASty on). Both forms are surfaced as editable env
/// rows so the user can adjust before installing.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SubPathRecipe {
    /// Short label shown next to the "Apply" button (e.g. "Grafana
    /// sub-path mode"). Not the env var key — purely human-readable.
    pub display_name: String,
    /// Env vars to add to the install form when the user applies this
    /// recipe. Values may contain `{name}`, `{host}`, `{scheme}` —
    /// see template note above.
    pub env: Vec<AppEnv>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InstallAppRequest {
    /// App name matching `[a-z0-9][a-z0-9_-]{0,62}`.
    pub name: String,
    /// Container image (e.g. "lscr.io/linuxserver/plex:latest").
    pub image: String,
    /// Ports to expose.
    #[serde(default)]
    pub ports: Vec<AppPort>,
    /// Environment variables.
    #[serde(default)]
    pub env: Vec<AppEnv>,
    /// Bind-mount volumes.
    #[serde(default)]
    pub volumes: Vec<AppVolume>,
    /// CPU limit (e.g. "0.5" for half a core, "2" for 2 cores).
    pub cpu_limit: Option<String>,
    /// Memory limit (e.g. "256m", "1g").
    pub memory_limit: Option<String>,
    /// Opt out of the strict bind-mount allowlist. Admin-only / audited /
    /// surfaced as a badge in the UI. Engine state and the host root are
    /// still rejected even with this set.
    #[serde(default)]
    pub allow_unsafe: bool,
    /// Optional FQDN to serve the app at via subdomain mode (e.g.
    /// `jellyfin.example.com`). When set, the install pipeline emits a
    /// host-matching Caddy route instead of the default path-prefix
    /// route, and skips the post-install probe (subdomain mode roots
    /// the app at `/`, so the absolute-asset-path failure mode the
    /// probe catches can't happen). Empty/omitted = path-prefix
    /// behaviour, the historical default.
    ///
    /// Conflict detection happens at the engine-binary layer before
    /// install runs (see deploy_simple in app_deploy.rs) so the
    /// operator doesn't pay for an image pull just to discover the
    /// hostname is taken.
    #[serde(default)]
    pub subdomain: Option<String>,
    /// Attach the container to a NASty-managed Docker network instead of
    /// (only) the default bridge. For a macvlan/ipvlan network the
    /// container gets its own LAN IP and is *not* reachable at
    /// `127.0.0.1:<host_port>`, so publishing host ports and reverse-proxy
    /// ingress are rejected/skipped for it (see install's mutual-exclusion).
    #[serde(default)]
    pub network: Option<String>,
    /// Optional static IPv4 within the chosen network's subnet.
    #[serde(default)]
    pub static_ip: Option<String>,
    /// Optional named credential pin(s). A simple app normally has at most one;
    /// the vector shape is shared with Compose apps that can span registries.
    #[serde(default)]
    pub registry_credential_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AppPort {
    /// Port name (e.g. "http", "webui").
    pub name: String,
    /// Container port number.
    pub container_port: u16,
    /// Host port to map to (optional, auto-assigned if omitted).
    pub host_port: Option<u16>,
    /// Protocol: "TCP" or "UDP" (default: TCP).
    #[serde(default = "default_tcp")]
    pub protocol: String,
}

fn default_tcp() -> String {
    "TCP".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AppEnv {
    pub name: String,
    pub value: String,
    /// Set by `apps.config` when this entry's value matches the image's
    /// own `Config.Env` default for the same key — i.e. the user didn't
    /// set it explicitly, it just came along with the image. The WebUI
    /// greys these rows out in Edit and shows an "Override" button so
    /// the user sees what the image provides without being misled into
    /// thinking they own it. Always `false` when the WebUI submits env
    /// back to the engine (install/update) — the engine doesn't read
    /// this field for create_container; it's purely an Edit-side hint.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_image_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AppVolume {
    /// Volume name (e.g. "config", "data").
    pub name: String,
    /// Mount path inside the container.
    pub mount_path: String,
    /// Host path (auto-generated under apps storage if empty).
    #[serde(default)]
    pub host_path: String,
}

// ── Compose types ──────────────────────────────────────────────

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InstallComposeRequest {
    /// App name matching `[a-z0-9][a-z0-9_-]{0,62}` (used as compose project name).
    pub name: String,
    /// Contents of docker-compose.yml.
    pub compose_file: String,
    /// Optional `.env` file contents. Compose reads it from the project
    /// directory for `${VAR}` substitution and defaults — the deployment
    /// method Immich/Nextcloud and similar expect. Absent or empty means
    /// no operator env. NASty's `COMPOSE_PROJECT_NAME` is managed
    /// separately and prepended automatically.
    #[serde(default)]
    pub env_file: Option<String>,
    #[serde(default)]
    pub registry_credential_ids: Option<Vec<String>>,
}

/// Compose app source returned by `apps.compose.get` for the editor.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ComposeContent {
    /// docker-compose.yml text.
    pub compose_file: String,
    /// Operator-provided `.env` text, or null when none was stored.
    /// NASty's managed `COMPOSE_PROJECT_NAME` header is stripped.
    pub env_file: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub registry_credential_ids: Vec<String>,
}

/// Set NASty-managed startup ordering for a compose stack (#437).
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetComposeStartupRequest {
    /// Compose stack name.
    pub name: String,
    /// When true, NASty owns this stack's boot startup: it forces
    /// `restart: "no"` (so Docker won't auto-start it) and brings it up in
    /// the configured order with the settle delay. When false, the stack
    /// reverts to its compose file's own restart policy.
    pub managed: bool,
    /// Position in the ordered boot sequence (ascending; ties by name).
    #[serde(default)]
    pub order: u32,
    /// Seconds to wait after this stack is up before starting the next.
    #[serde(default)]
    pub delay_secs: u32,
}

/// Startup config of one compose stack, for the WebUI's Startup-order view.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ComposeStartupEntry {
    pub name: String,
    pub managed: bool,
    pub order: u32,
    pub delay_secs: u32,
}

// ── Ingress types ──────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AppIngress {
    /// App name.
    pub name: String,
    /// Host port to proxy to.
    pub host_port: u16,
    /// URL path prefix (e.g. "/apps/plex/"). Always set; in subdomain
    /// mode it's purely informational (the WebUI prefers the
    /// `subdomain`-derived URL for the Open button) since the app
    /// answers at root under the configured hostname.
    pub path: String,
    /// Fully-qualified hostname the app is served under when subdomain
    /// mode is on (e.g. `jellyfin.example.com`). When set, Caddy
    /// matches the route by `host` rather than path-prefix, and the
    /// app sees itself rooted at `/` — sidestepping the absolute-asset
    /// failure mode that #219's probe disables path-prefix ingress for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subdomain: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetIngressRequest {
    /// App name.
    pub name: String,
    /// Host port to proxy to.
    pub host_port: u16,
    /// Opt into subdomain mode by providing a fully-qualified hostname
    /// (e.g. `jellyfin.example.com`). When set, the engine emits a
    /// host-matching Caddy route instead of the default
    /// `/apps/<name>/` path-prefix route, and persists the choice in
    /// the app manifest so engine restarts preserve it. Set to `null`
    /// or omit to use path-prefix mode (the historical default).
    #[serde(default)]
    pub subdomain: Option<String>,
}

// ── Port check types ──────────────────────────────────────────

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CheckPortsRequest {
    /// Ports to check for conflicts.
    pub ports: Vec<u16>,
    /// App name to exclude from conflict check (for updates).
    #[serde(default)]
    pub exclude_app: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct PortConflict {
    /// The port that has a conflict.
    pub port: u16,
    /// What is using this port (e.g. "caddy", "app:plex").
    pub used_by: String,
}

// ── Device check types ────────────────────────────────────────

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CheckDevicesRequest {
    /// Host device paths to check, e.g. `/dev/dri/renderD128`. Anything
    /// after the first colon (the in-container path or cgroup perms) is
    /// the caller's job to strip — this RPC only stat()s host paths.
    pub paths: Vec<String>,
}

/// One missing device. `parent_exists` lets the UI distinguish between
/// "device doesn't exist but its parent dir does" (likely the host has
/// some GPU but not the requested one) and "parent dir is missing too"
/// (likely the relevant kernel module isn't loaded — `/dev/dri` not
/// being present means no DRM driver bound any display device).
#[derive(Debug, Serialize, JsonSchema)]
pub struct DeviceMissing {
    /// The device path the caller asked about, echoed back.
    pub path: String,
    /// True when the path's parent directory exists on the host.
    pub parent_exists: bool,
}

// ── Volume permission check types ─────────────────────────────

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CheckVolumesRequest {
    /// Full docker-compose YAML text. Server parses it and stat()s each
    /// bind-mount source. Sent in full (rather than per-volume) so the
    /// server can correlate sources with their owning service's `user:`
    /// field — that's the comparison we make.
    pub compose: String,
}

// ── Compose lint types (#439) ─────────────────────────────────

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CheckComposeRequest {
    /// Full docker-compose YAML text, as it sits in the editor.
    pub compose: String,
}

/// One validation finding from `apps.check_compose`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ComposeDiagnostic {
    /// 1-based line in the compose text, when the validator names one.
    /// Schema-level findings (e.g. an unknown property) often don't.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub message: String,
}

/// Result of `apps.check_compose` — the same validation deploy runs,
/// surfaced live so the editor can underline problems before the user
/// commits to a deploy.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CheckComposeResult {
    /// False when schema validation couldn't run (docker compose not
    /// on PATH — apps disabled, or a stripped-down box). YAML syntax is
    /// still checked in-process; the UI shouldn't claim "fully valid"
    /// when this is false.
    pub schema_checked: bool,
    pub valid: bool,
    pub diagnostics: Vec<ComposeDiagnostic>,
}

/// One bind-mount whose host owner doesn't match what the container
/// will run as (or whose host path is missing). Returned by
/// `apps.check_volumes`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct VolumeMismatch {
    pub service: String,
    pub host_path: String,
    pub mount_path: String,
    pub expected_uid: u32,
    pub expected_gid: Option<u32>,
    /// Owner UID on the host. None when the path doesn't exist yet.
    pub current_uid: Option<u32>,
    pub current_gid: Option<u32>,
    /// True when the source path exists on the host. False = the
    /// directory will be created by the deploy pipeline; we'll chown
    /// it to expected at create time, so it's informational rather
    /// than an error.
    pub exists: bool,
    /// True when the path is `/fs/<X>/…` and `<X>` is not a mounted
    /// filesystem. Distinct from `!exists` because pre-create would
    /// `mkdir -p` it on rootfs — a hard error the user must fix in
    /// their compose, not a "we'll create it for you" hint.
    #[serde(default)]
    pub filesystem_missing: bool,
    /// 1-based line number of the volume entry in the compose file
    /// (for editor underlining). Best-effort: we substring-match the
    /// host path against the source; ambiguous duplicates resolve to
    /// the first occurrence.
    pub line: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FixVolumePermsRequest {
    /// Existing, non-symlink host bind-mount source to chown. Validated against
    /// the same forbidden-bind rules as compose deploys.
    pub host_path: String,
    pub uid: u32,
    pub gid: u32,
    /// When true, recurse into the directory tree. Off by default
    /// because recursive chown on a path like `/fs/tank/media` rewrites
    /// ownership on every existing file under it — almost never what
    /// the user wants if the path was pre-populated.
    #[serde(default)]
    pub recursive: bool,
}

/// One bind-mount extracted from a compose file. Used both by
/// `check_volumes` (read-only) and the install pipeline's auto-chown
/// step (it pre-creates missing dirs with the right ownership).
#[derive(Debug, Clone)]
pub struct ComposeBind {
    pub service: String,
    pub host_path: String,
    pub mount_path: String,
    pub expected_uid: Option<u32>,
    pub expected_gid: Option<u32>,
}

// ── Service ─────────────────────────────────────────────────────

pub struct AppsService {
    docker: std::sync::Mutex<Option<Docker>>,
    /// Serializes enabled/storage configuration changes with appdata relocation
    /// so Disable cannot race a stale writer or restart.
    config_mutations: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// Serializes read-modify-write updates to encrypted registry state.
    registry_mutations: std::sync::Arc<tokio::sync::RwLock<()>>,
    /// Serializes app lifecycle decisions that must remain stable through
    /// authorization and execution.
    app_mutations: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// Serializes Compose source swaps and lifecycle operations.
    compose_mutations: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// Previous-sample cache for `apps.stats`, keyed by container ID.
    /// The Docker stats endpoint needs *two* samples to compute deltas
    /// (CPU %, network rate, etc.); the natural API for that
    /// (`one_shot: false`) makes Docker wait internally for a second
    /// sample, taking 1-2 seconds per call. Instead we ask for a
    /// single instant frame and remember the previous one here, so
    /// every poll responds immediately and the delta math is done
    /// locally.
    prev_stats: tokio::sync::Mutex<
        std::collections::HashMap<String, bollard::models::ContainerStatsResponse>,
    >,
    /// Live/last state of the appdata relocation job (#436). Arc so the
    /// spawned move task can update it without holding `self`.
    appdata_relocate: std::sync::Arc<tokio::sync::Mutex<Option<AppdataRelocateStatus>>>,
}

pub struct RegistryCredentialsReadGuard {
    _guard: tokio::sync::OwnedRwLockReadGuard<()>,
}

pub struct AppRegistryReadGuard {
    _app_guard: tokio::sync::OwnedMutexGuard<()>,
    _registry_guard: tokio::sync::OwnedRwLockReadGuard<()>,
}

struct ComposeUpdateRollback<'a> {
    name: &'a str,
    compose_path: &'a Path,
    env_path: &'a Path,
    previous_compose: &'a [u8],
    previous_env: Option<&'a [u8]>,
    previous_registry_credential_ids: &'a [String],
    registry_guard: &'a AppRegistryReadGuard,
    reapply: bool,
}

#[derive(Serialize, Deserialize)]
struct ComposeDeploymentTransaction {
    previous_compose: Option<Vec<u8>>,
    previous_env: Option<Vec<u8>>,
    previous_meta: Option<Vec<u8>>,
    previous_registry_credential_ids: Vec<String>,
    previous_images: HashMap<String, String>,
}

/// Progress/outcome of an `apps.appdata.relocate` run. One at a time;
/// in-memory only (a relocation doesn't survive an engine restart —
/// the symlink/config flip is the last step, so a crash mid-copy
/// leaves the old location fully intact).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AppdataRelocateStatus {
    pub running: bool,
    /// `stopping_apps` → `copying` → `switching` → `restarting` →
    /// `done` | `failed`.
    pub phase: String,
    /// Target filesystem name (the `<X>` of `/fs/<X>/appdata`).
    pub target_fs: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// On success: the previous appdata path, left in place as a safety
    /// copy for the operator to delete after verifying the move.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// Apps that bind `/appdata` and were stopped for the move.
    pub affected_apps: Vec<String>,
}

impl Default for AppsService {
    fn default() -> Self {
        Self::new()
    }
}

impl AppsService {
    pub fn new() -> Self {
        let docker = Docker::connect_with_unix_defaults()
            .or_else(|_| {
                Docker::connect_with_unix("/var/run/docker.sock", 120, bollard::API_DEFAULT_VERSION)
            })
            .ok();
        if docker.is_none() {
            info!("Docker not available at startup — will connect on demand");
        }
        Self {
            docker: std::sync::Mutex::new(docker),
            config_mutations: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            registry_mutations: std::sync::Arc::new(tokio::sync::RwLock::new(())),
            app_mutations: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            compose_mutations: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            prev_stats: tokio::sync::Mutex::new(std::collections::HashMap::new()),
            appdata_relocate: std::sync::Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    /// Get a reference to the bollard Docker client (for use by deploy streaming).
    pub fn docker_client(&self) -> Result<Docker, AppsError> {
        self.docker_conn()
    }

    fn docker_conn(&self) -> Result<Docker, AppsError> {
        let guard = self.docker.lock().unwrap();
        if let Some(ref d) = *guard {
            return Ok(d.clone());
        }
        drop(guard);
        // Try to connect (Docker may have started after engine). Keep the
        // bollard error in the message so a permission-denied vs
        // socket-not-found can be distinguished without re-running.
        let d = Docker::connect_with_unix_defaults()
            .or_else(|_| {
                Docker::connect_with_unix("/var/run/docker.sock", 120, bollard::API_DEFAULT_VERSION)
            })
            .map_err(|e| AppsError::NotReady(format!("Docker socket not available: {e}")))?;
        *self.docker.lock().unwrap() = Some(d.clone());
        info!("Connected to Docker socket");
        Ok(d)
    }

    fn docker(&self) -> Result<Docker, AppsError> {
        self.docker_conn()
    }

    pub async fn registry_credentials_list(&self) -> Result<Vec<RegistryCredential>, AppsError> {
        let mut credentials: Vec<_> = load_registry_credentials()
            .await?
            .credentials
            .iter()
            .map(StoredRegistryCredential::redacted)
            .collect();
        credentials.sort_by(|a, b| {
            a.registry
                .cmp(&b.registry)
                .then_with(|| a.label.cmp(&b.label))
        });
        Ok(credentials)
    }

    pub async fn registry_credentials_create(
        &self,
        request: CreateRegistryCredentialRequest,
    ) -> Result<RegistryCredential, AppsError> {
        let label = validate_registry_field(&request.label, "label")?;
        let username = validate_registry_field(&request.username, "username")?;
        let registry = canonical_registry_host(&request.registry)?;
        if request.secret.is_empty() {
            return Err(invalid_registry_credential("secret must not be empty"));
        }

        let _guard = self.registry_mutations.write().await;
        let mut state = load_registry_credentials().await?;
        if state.credentials.iter().any(|credential| {
            credential.registry == registry && credential.label.eq_ignore_ascii_case(&label)
        }) {
            return Err(invalid_registry_credential(format!(
                "label '{label}' is already in use for registry '{registry}'"
            )));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let secret_name = format!("nasty.apps.registry.{id}.secret");
        let secret_encrypted = nasty_common::secrets::encrypt(&secret_name, &request.secret)
            .await
            .map_err(|error| {
                AppsError::CommandFailed(format!(
                    "encrypt registry credential (plaintext was not stored): {error}"
                ))
            })?;
        let stored = StoredRegistryCredential {
            id,
            label,
            registry,
            username,
            secret_encrypted,
        };
        let result = stored.redacted();
        state.credentials.push(stored);
        save_registry_credentials(&state).await?;
        Ok(result)
    }

    pub async fn registry_credentials_update(
        &self,
        request: UpdateRegistryCredentialRequest,
    ) -> Result<RegistryCredential, AppsError> {
        let label = validate_registry_field(&request.label, "label")?;
        let username = validate_registry_field(&request.username, "username")?;
        if request.secret.as_deref() == Some("") {
            return Err(invalid_registry_credential(
                "secret must be omitted or non-empty",
            ));
        }

        let _guard = self.registry_mutations.write().await;
        let mut state = load_registry_credentials().await?;
        let registry = state
            .credentials
            .iter()
            .find(|credential| credential.id == request.id)
            .map(|credential| credential.registry.clone())
            .ok_or_else(|| invalid_registry_credential("credential not found"))?;
        if state.credentials.iter().any(|credential| {
            credential.id != request.id
                && credential.registry == registry
                && credential.label.eq_ignore_ascii_case(&label)
        }) {
            return Err(invalid_registry_credential(format!(
                "label '{label}' is already in use for registry '{registry}'"
            )));
        }
        let credential = state
            .credentials
            .iter_mut()
            .find(|credential| credential.id == request.id)
            .expect("credential existence checked above");
        credential.label = label;
        credential.username = username;
        if let Some(secret) = request.secret {
            credential.secret_encrypted =
                nasty_common::secrets::encrypt(&credential.secret_name(), &secret)
                    .await
                    .map_err(|error| {
                        AppsError::CommandFailed(format!(
                            "encrypt registry credential (old secret retained): {error}"
                        ))
                    })?;
        }
        let result = credential.redacted();
        save_registry_credentials(&state).await?;
        Ok(result)
    }

    pub async fn registry_credentials_delete(&self, id: &str) -> Result<(), AppsError> {
        let _guard = self.registry_mutations.write().await;
        let mut state = load_registry_credentials().await?;
        if !state
            .credentials
            .iter()
            .any(|credential| credential.id == id)
        {
            return Err(invalid_registry_credential("credential not found"));
        }
        let references = apps_referencing_registry_credential(id).await?;
        if !references.is_empty() {
            return Err(invalid_registry_credential(format!(
                "credential is used by app(s): {}",
                references.join(", ")
            )));
        }
        state.credentials.retain(|credential| credential.id != id);
        save_registry_credentials(&state).await
    }

    pub async fn validate_registry_credential_ids(&self, ids: &[String]) -> Result<(), AppsError> {
        let state = load_registry_credentials().await?;
        let mut seen = std::collections::HashSet::new();
        for id in ids {
            if !seen.insert(id) {
                return Err(invalid_registry_credential(format!(
                    "credential '{id}' was selected more than once"
                )));
            }
            if !state
                .credentials
                .iter()
                .any(|credential| &credential.id == id)
            {
                return Err(invalid_registry_credential(format!(
                    "credential '{id}' does not exist"
                )));
            }
        }
        Ok(())
    }

    pub async fn validate_registry_bindings(
        &self,
        images: &[String],
        ids: &[String],
    ) -> Result<(), AppsError> {
        self.validate_registry_credential_ids(ids).await?;
        if ids.is_empty() {
            return Ok(());
        }
        let registries = images
            .iter()
            .map(|image| parse_image_ref(image).map(|parsed| parsed.registry))
            .collect::<Result<std::collections::HashSet<_>, _>>()?;
        let state = load_registry_credentials().await?;
        let mut pinned_registries = std::collections::HashSet::new();
        for credential in state
            .credentials
            .iter()
            .filter(|credential| ids.contains(&credential.id))
        {
            if !registries.contains(&credential.registry) {
                return Err(invalid_registry_credential(format!(
                    "credential '{}' does not match any app image registry",
                    credential.label
                )));
            }
            if !pinned_registries.insert(&credential.registry) {
                return Err(invalid_registry_credential(format!(
                    "more than one credential is pinned for registry '{}'",
                    credential.registry
                )));
            }
        }
        Ok(())
    }

    pub async fn app_registry_credential_ids(&self, app_name: &str) -> Vec<String> {
        load_registry_credential_ids(app_name).await
    }

    pub async fn registry_credentials_read_guard(&self) -> RegistryCredentialsReadGuard {
        RegistryCredentialsReadGuard {
            _guard: self.registry_mutations.clone().read_owned().await,
        }
    }

    pub async fn app_registry_read_guard(&self) -> AppRegistryReadGuard {
        let app_guard = self.app_mutations.clone().lock_owned().await;
        let registry_guard = self.registry_mutations.clone().read_owned().await;
        AppRegistryReadGuard {
            _app_guard: app_guard,
            _registry_guard: registry_guard,
        }
    }

    pub async fn compose_mutation_guard(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.compose_mutations.clone().lock_owned().await
    }

    /// Serialize storage deletion checks with Apps enablement and appdata relocation.
    pub async fn storage_config_guard(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.config_mutations.clone().lock_owned().await
    }

    pub async fn ensure_new_app_name_available(&self, app_name: &str) -> Result<(), AppsError> {
        validate_new_app_name(app_name)?;
        let mut filters = HashMap::new();
        filters.insert(
            "label".to_string(),
            vec![format!("com.docker.compose.project={app_name}")],
        );
        let compose_containers = self
            .docker()?
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters),
                ..Default::default()
            }))
            .await?;
        if Path::new(COMPOSE_DIR).join(app_name).exists()
            || Path::new(COMPOSE_DIR)
                .join(format!("{app_name}.json"))
                .exists()
            || self.container_exists(&container_name(app_name)).await
            || !compose_containers.is_empty()
        {
            return Err(AppsError::AppAlreadyExists(app_name.to_string()));
        }
        Ok(())
    }

    pub async fn begin_compose_deployment_transaction(
        &self,
        app_name: &str,
        guard: &AppRegistryReadGuard,
    ) -> Result<(), AppsError> {
        validate_app_name(app_name)?;
        let project_dir = Path::new(COMPOSE_DIR).join(app_name);
        tokio::fs::create_dir_all(&project_dir).await?;
        let marker = project_dir.join(COMPOSE_TRANSACTION_FILE);
        if marker.exists() {
            self.rollback_compose_deployment_transaction(app_name, guard, true)
                .await?;
            tokio::fs::create_dir_all(&project_dir).await?;
        }

        let read_optional = |path: PathBuf| async move {
            match tokio::fs::read(path).await {
                Ok(content) => Ok(Some(content)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(AppsError::Io(error)),
            }
        };
        let mut filters = HashMap::new();
        filters.insert(
            "label".to_string(),
            vec![format!("com.docker.compose.project={app_name}")],
        );
        let previous_images = self
            .docker()?
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters),
                ..Default::default()
            }))
            .await?
            .into_iter()
            .filter_map(|container| Some((container.image?, container.image_id?)))
            .filter(|(image, _)| !image.contains('@'))
            .collect();
        let transaction = ComposeDeploymentTransaction {
            previous_compose: read_optional(project_dir.join("docker-compose.yml")).await?,
            previous_env: read_optional(project_dir.join(".env")).await?,
            previous_meta: read_optional(project_dir.join(".nasty-meta.json")).await?,
            previous_registry_credential_ids: load_registry_credential_ids_strict(app_name).await?,
            previous_images,
        };
        let content = serde_json::to_vec(&transaction).map_err(|error| {
            AppsError::CommandFailed(format!("serialize compose transaction: {error}"))
        })?;
        let temp = project_dir.join(format!(
            ".nasty-deployment-transaction.{}.tmp",
            uuid::Uuid::new_v4()
        ));
        let result = async {
            let mut options = tokio::fs::OpenOptions::new();
            options.write(true).create_new(true).mode(0o600);
            let mut file = options.open(&temp).await?;
            file.write_all(&content).await?;
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&temp, &marker).await?;
            tokio::fs::File::open(&project_dir).await?.sync_all().await
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&temp).await;
        }
        result.map_err(AppsError::Io)
    }

    pub async fn sync_compose_deployment_files(&self, app_name: &str) -> Result<(), AppsError> {
        validate_app_name(app_name)?;
        let project_dir = Path::new(COMPOSE_DIR).join(app_name);
        for path in [
            project_dir.join("docker-compose.yml"),
            project_dir.join(".env"),
            project_dir.join(".nasty-meta.json"),
            Path::new(COMPOSE_DIR).join(format!("{app_name}.json")),
        ] {
            if path.exists() {
                tokio::fs::File::open(path).await?.sync_all().await?;
            }
        }
        tokio::fs::File::open(&project_dir)
            .await?
            .sync_all()
            .await?;
        tokio::fs::File::open(COMPOSE_DIR).await?.sync_all().await?;
        Ok(())
    }

    pub async fn finish_compose_deployment_transaction(
        &self,
        app_name: &str,
    ) -> Result<(), AppsError> {
        validate_app_name(app_name)?;
        let project_dir = Path::new(COMPOSE_DIR).join(app_name);
        let marker = project_dir.join(COMPOSE_TRANSACTION_FILE);
        self.sync_compose_deployment_files(app_name).await?;
        let mut entries = tokio::fs::read_dir(&project_dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if (name.starts_with(".nasty-compose-")
                || name.starts_with(".nasty-env-")
                || name.starts_with(".nasty-deployment-transaction."))
                && name != COMPOSE_TRANSACTION_FILE
            {
                tokio::fs::remove_file(entry.path()).await?;
            }
        }
        tokio::fs::File::open(&project_dir)
            .await?
            .sync_all()
            .await?;
        tokio::fs::File::open(COMPOSE_DIR).await?.sync_all().await?;
        match tokio::fs::remove_file(&marker).await {
            Ok(()) => {
                tokio::fs::File::open(&project_dir)
                    .await?
                    .sync_all()
                    .await?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(AppsError::Io(error)),
        }
        Ok(())
    }

    pub async fn rollback_compose_deployment_transaction(
        &self,
        app_name: &str,
        guard: &AppRegistryReadGuard,
        reconcile_docker: bool,
    ) -> Result<(), AppsError> {
        let project_dir = Path::new(COMPOSE_DIR).join(app_name);
        let marker = project_dir.join(COMPOSE_TRANSACTION_FILE);
        let content = match tokio::fs::read(&marker).await {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(AppsError::Io(error)),
        };
        let transaction: ComposeDeploymentTransaction =
            serde_json::from_slice(&content).map_err(|error| {
                AppsError::CommandFailed(format!("parse compose transaction: {error}"))
            })?;

        let compose_path = project_dir.join("docker-compose.yml");
        let env_path = project_dir.join(".env");
        let meta_path = project_dir.join(".nasty-meta.json");
        let had_previous_compose = transaction.previous_compose.is_some();
        if reconcile_docker && !had_previous_compose {
            self.remove_compose_project_runtime(app_name).await?;
        }
        match transaction.previous_compose {
            Some(content) => tokio::fs::write(&compose_path, content).await?,
            None => {
                let _ = tokio::fs::remove_file(&compose_path).await;
            }
        }
        match transaction.previous_env {
            Some(content) => tokio::fs::write(&env_path, content).await?,
            None => {
                let _ = tokio::fs::remove_file(&env_path).await;
            }
        }
        match transaction.previous_meta {
            Some(content) => tokio::fs::write(&meta_path, content).await?,
            None => {
                let _ = tokio::fs::remove_file(&meta_path).await;
            }
        }
        self.set_app_registry_credential_ids_with_guard(
            app_name,
            &transaction.previous_registry_credential_ids,
            guard,
        )
        .await?;

        if !compose_path.exists() {
            let sidecar = Path::new(COMPOSE_DIR).join(format!("{app_name}.json"));
            if let Err(error) = tokio::fs::remove_file(&sidecar).await
                && error.kind() != std::io::ErrorKind::NotFound
            {
                return Err(AppsError::Io(error));
            }
            tokio::fs::remove_dir_all(&project_dir).await?;
            tokio::fs::File::open(COMPOSE_DIR).await?.sync_all().await?;
            return Ok(());
        }
        for (image, image_id) in transaction.previous_images {
            let output = Command::new("docker")
                .args(["image", "tag", &image_id, &image])
                .output()
                .await
                .map_err(|error| AppsError::CommandFailed(error.to_string()))?;
            if !output.status.success() {
                return Err(AppsError::DockerFailed(format!(
                    "restore image tag '{image}': {}",
                    String::from_utf8_lossy(&output.stderr)
                )));
            }
        }
        if reconcile_docker {
            let mut args = vec!["compose".to_string()];
            args.extend(compose_file_args(app_name));
            args.extend([
                "--project-name".to_string(),
                app_name.to_string(),
                "up".to_string(),
                "-d".to_string(),
                "--pull".to_string(),
                "never".to_string(),
                "--no-build".to_string(),
                "--remove-orphans".to_string(),
            ]);
            let output = Command::new("docker").args(&args).output().await?;
            if !output.status.success() {
                return Err(AppsError::DockerFailed(
                    String::from_utf8_lossy(&output.stderr).into_owned(),
                ));
            }
        }
        self.finish_compose_deployment_transaction(app_name).await
    }

    async fn remove_compose_project_runtime(&self, app_name: &str) -> Result<(), AppsError> {
        let docker = self.docker()?;
        let mut filters = HashMap::new();
        filters.insert(
            "label".to_string(),
            vec![format!("com.docker.compose.project={app_name}")],
        );
        let containers = docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters.clone()),
                ..Default::default()
            }))
            .await?;
        for container in containers {
            if let Some(id) = container.id {
                docker
                    .remove_container(
                        &id,
                        Some(RemoveContainerOptions {
                            force: true,
                            ..Default::default()
                        }),
                    )
                    .await?;
            }
        }
        let networks = docker
            .list_networks(Some(ListNetworksOptions {
                filters: Some(filters),
            }))
            .await?;
        for network in networks {
            if let Some(id) = network.id {
                docker.remove_network(&id).await?;
            }
        }
        Ok(())
    }

    async fn recover_compose_deployment_transactions(&self) {
        let app_registry_guard = self.app_registry_read_guard().await;
        let _compose_guard = self.compose_mutation_guard().await;
        let mut entries = match tokio::fs::read_dir(COMPOSE_DIR).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                warn!(%error, "could not scan for interrupted compose deployments");
                return;
            }
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            if !entry.path().is_dir() {
                continue;
            }
            let marker = entry.path().join(COMPOSE_TRANSACTION_FILE);
            if !marker.exists() {
                if !entry.path().join("docker-compose.yml").exists() {
                    let mut children = match tokio::fs::read_dir(entry.path()).await {
                        Ok(children) => children,
                        Err(_) => continue,
                    };
                    let mut staging_only = true;
                    while let Ok(Some(child)) = children.next_entry().await {
                        let name = child.file_name();
                        let name = name.to_string_lossy();
                        if !name.starts_with(".nasty-compose-")
                            && !name.starts_with(".nasty-env-")
                            && !name.starts_with(".nasty-deployment-transaction.")
                        {
                            staging_only = false;
                            break;
                        }
                    }
                    if staging_only
                        && let Err(error) = tokio::fs::remove_dir_all(entry.path()).await
                    {
                        warn!(%error, path = %entry.path().display(), "failed to remove abandoned compose staging directory");
                    }
                }
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if let Err(error) = validate_app_name(&name) {
                warn!(%error, app = name, "refusing to recover invalid compose app name");
                continue;
            }
            if let Err(error) = self
                .rollback_compose_deployment_transaction(&name, &app_registry_guard, true)
                .await
            {
                error!(%error, app = name, "failed to recover interrupted compose deployment");
                self.stop_compose_project_containers(&name).await;
            } else {
                warn!(app = name, "recovered interrupted compose deployment");
            }
        }
    }

    async fn stop_compose_project_containers(&self, app_name: &str) {
        let docker = match self.docker() {
            Ok(docker) => docker,
            Err(error) => {
                error!(%error, app = app_name, "could not stop unresolved compose project");
                return;
            }
        };
        let mut filters = HashMap::new();
        filters.insert(
            "label".to_string(),
            vec![format!("com.docker.compose.project={app_name}")],
        );
        let containers = match docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters),
                ..Default::default()
            }))
            .await
        {
            Ok(containers) => containers,
            Err(error) => {
                error!(%error, app = app_name, "could not list unresolved compose project containers");
                return;
            }
        };
        for container in containers {
            let Some(id) = container.id else {
                continue;
            };
            if let Err(error) = docker
                .stop_container(
                    &id,
                    Some(StopContainerOptions {
                        t: Some(0),
                        signal: None,
                    }),
                )
                .await
            {
                error!(%error, app = app_name, container = id, "could not stop unresolved compose container");
            }
        }
    }

    pub async fn image_has_matching_registry_credentials(
        &self,
        image: &str,
    ) -> Result<bool, AppsError> {
        let registry = parse_image_ref(image)?.registry;
        Ok(load_registry_credentials()
            .await?
            .credentials
            .iter()
            .any(|credential| credential.registry == registry))
    }

    pub async fn set_app_registry_credential_ids(
        &self,
        app_name: &str,
        ids: &[String],
    ) -> Result<(), AppsError> {
        validate_app_name(app_name)?;
        let _guard = self.registry_mutations.read().await;
        self.set_app_registry_credential_ids_inner(app_name, ids)
            .await
    }

    pub async fn set_app_registry_credential_ids_with_guard(
        &self,
        app_name: &str,
        ids: &[String],
        _guard: &AppRegistryReadGuard,
    ) -> Result<(), AppsError> {
        validate_app_name(app_name)?;
        self.set_app_registry_credential_ids_inner(app_name, ids)
            .await
    }

    async fn set_app_registry_credential_ids_inner(
        &self,
        app_name: &str,
        ids: &[String],
    ) -> Result<(), AppsError> {
        self.validate_registry_credential_ids(ids).await?;
        save_registry_credential_ids(app_name, ids).await
    }

    pub async fn compose_images(&self, app_name: &str) -> Result<Vec<String>, AppsError> {
        validate_app_name(app_name)?;
        let path = Path::new(COMPOSE_DIR)
            .join(app_name)
            .join("docker-compose.yml");
        self.compose_images_from_path(&path, None).await
    }

    pub async fn compose_images_from_path(
        &self,
        path: &Path,
        env_path: Option<&Path>,
    ) -> Result<Vec<String>, AppsError> {
        effective_compose_inventory(path, env_path)
            .await
            .map(|(_, images, _)| images)
    }

    pub async fn compose_image_plan_from_path(
        &self,
        path: &Path,
        env_path: Option<&Path>,
    ) -> Result<ComposeImagePlan, AppsError> {
        let (_, images, pull_policies) = effective_compose_inventory(path, env_path).await?;
        let docker = self.docker()?;
        let now = Utc::now();
        let mut pull_images = Vec::new();
        for image in &images {
            let policy = *pull_policies
                .get(image)
                .expect("effective pullable image has a pull policy");
            let (image_present, last_tag_time) = match policy {
                ComposePullPolicy::Always => (false, None),
                _ => match docker.inspect_image(image).await {
                    Ok(inspect) => (
                        true,
                        inspect.metadata.and_then(|metadata| metadata.last_tag_time),
                    ),
                    Err(_) => (false, None),
                },
            };
            if compose_pull_due(policy, image_present, last_tag_time, now) {
                pull_images.push(image.clone());
            }
        }
        Ok(ComposeImagePlan {
            images,
            pull_images,
        })
    }

    async fn pull_due_compose_images(&self, app_name: &str) -> Result<(), AppsError> {
        let credential_ids = load_registry_credential_ids(app_name).await;
        let path = Path::new(COMPOSE_DIR)
            .join(app_name)
            .join("docker-compose.yml");
        let plan = self.compose_image_plan_from_path(&path, None).await?;
        self.validate_registry_bindings(&plan.images, &credential_ids)
            .await?;
        for image in plan.pull_images {
            self.pull_image(&image, &credential_ids, false).await?;
        }
        Ok(())
    }

    /// Resolve exactly one credential for an image. Explicit matching pins win;
    /// otherwise one host match is automatic, zero is anonymous, and multiple
    /// matches are rejected rather than choosing credentials unpredictably.
    pub async fn registry_credentials_for_image(
        &self,
        image: &str,
        pinned_ids: &[String],
    ) -> Result<Option<DockerCredentials>, AppsError> {
        let parsed = parse_image_ref(image)?;
        let state = load_registry_credentials().await?;
        for id in pinned_ids {
            if !state
                .credentials
                .iter()
                .any(|credential| &credential.id == id)
            {
                return Err(invalid_registry_credential(format!(
                    "credential '{id}' does not exist"
                )));
            }
        }

        let mut pinned_matches = state.credentials.iter().filter(|credential| {
            pinned_ids.contains(&credential.id) && credential.registry == parsed.registry
        });
        let pinned = pinned_matches.next();
        if pinned.is_some() && pinned_matches.next().is_some() {
            return Err(invalid_registry_credential(format!(
                "multiple pinned credentials match registry '{}'",
                parsed.registry
            )));
        }

        let credential = if let Some(credential) = pinned {
            Some(credential)
        } else {
            let mut matches = state
                .credentials
                .iter()
                .filter(|credential| credential.registry == parsed.registry);
            let first = matches.next();
            if first.is_some() && matches.next().is_some() {
                return Err(invalid_registry_credential(format!(
                    "multiple credentials match registry '{}'; pin one on the app",
                    parsed.registry
                )));
            }
            first
        };

        let Some(credential) = credential else {
            return Ok(None);
        };
        let password =
            nasty_common::secrets::decrypt(&credential.secret_name(), &credential.secret_encrypted)
                .await
                .map_err(|error| {
                    AppsError::CommandFailed(format!(
                        "decrypt registry credential '{}': {error}",
                        credential.label
                    ))
                })?;
        Ok(Some(DockerCredentials {
            username: Some(credential.username.clone()),
            password: Some(password),
            serveraddress: Some(credential.registry.clone()),
            ..Default::default()
        }))
    }

    // ── Managed Docker networks ─────────────────────────────

    /// List Docker networks (excluding the host/null built-ins),
    /// annotated with managed/exists/attached_apps. Managed networks
    /// show their authoritative persisted spec; others are derived from
    /// live Docker state. Persisted networks absent from Docker are
    /// appended with `exists=false` (boot reconcile will recreate them).
    pub async fn network_list(&self) -> Result<Vec<NetworkSummary>, AppsError> {
        self.require_ready().await?;
        let docker = self.docker()?;
        let nets = docker
            .list_networks(None::<ListNetworksOptions>)
            .await
            .map_err(|e| AppsError::DockerFailed(format!("list networks: {e}")))?;
        let persisted = load_networks().networks;
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for n in nets {
            let name = match &n.name {
                Some(s) if !s.is_empty() => s.clone(),
                _ => continue,
            };
            let driver = n.driver.clone().unwrap_or_default();
            if matches!(driver.as_str(), "host" | "null") {
                continue;
            }
            let labels = n.labels.clone().unwrap_or_default();
            let managed = labels.get(LABEL_NET_MANAGED).map(|v| v == "true") == Some(true);
            let spec = match persisted.iter().find(|p| p.name == name) {
                Some(p) => p.clone(),
                None => {
                    let (subnet, gateway, ip_range) = n
                        .ipam
                        .as_ref()
                        .and_then(|i| i.config.as_ref())
                        .and_then(|c| c.first())
                        .map(|c| (c.subnet.clone(), c.gateway.clone(), c.ip_range.clone()))
                        .unwrap_or((None, None, None));
                    ManagedNetwork {
                        name: name.clone(),
                        driver,
                        parent: n.options.as_ref().and_then(|o| o.get("parent")).cloned(),
                        subnet,
                        gateway,
                        ip_range,
                        vlan: None,
                        host_shim: false,
                        shim_ip: None,
                    }
                }
            };
            // Computed for every network, managed or external, so the UI can
            // disable "Remove" while containers are still attached. The engine's
            // network_remove refuses an in-use network regardless, but the count
            // lets the button reflect that up front.
            let attached_apps = docker
                .inspect_network(&name, None::<InspectNetworkOptions>)
                .await
                .ok()
                .and_then(|ni| ni.containers)
                .map(|c| c.into_values().filter_map(|e| e.name).collect())
                .unwrap_or_default();
            seen.insert(name);
            out.push(NetworkSummary {
                spec,
                exists: true,
                managed,
                attached_apps,
            });
        }
        for spec in persisted {
            if !seen.contains(&spec.name) {
                out.push(NetworkSummary {
                    spec,
                    exists: false,
                    managed: true,
                    attached_apps: Vec::new(),
                });
            }
        }
        sort_network_summaries(&mut out);
        Ok(out)
    }

    /// Create a NASty-managed Docker network and persist its spec.
    pub async fn network_create(
        &self,
        spec: ManagedNetwork,
        host_ifaces: &[IfaceInfo],
    ) -> Result<(), AppsError> {
        self.require_ready().await?;
        validate_network_spec(&spec, host_ifaces)?;
        let docker = self.docker()?;
        if docker
            .inspect_network(&spec.name, None::<InspectNetworkOptions>)
            .await
            .is_ok()
        {
            return Err(invalid_net(format!(
                "a Docker network named '{}' already exists",
                spec.name
            )));
        }

        let mut options = std::collections::HashMap::new();
        if let Some(p) = &spec.parent {
            let parent = match spec.vlan {
                Some(v) => format!("{p}.{v}"),
                None => p.clone(),
            };
            options.insert("parent".to_string(), parent);
        }
        let ipam = spec.subnet.as_ref().map(|subnet| Ipam {
            driver: Some("default".to_string()),
            config: Some(vec![IpamConfig {
                subnet: Some(subnet.clone()),
                gateway: spec.gateway.clone(),
                ip_range: spec.ip_range.clone(),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let mut labels = std::collections::HashMap::new();
        labels.insert(LABEL_NET_MANAGED.to_string(), "true".to_string());
        if let Some(p) = &spec.parent {
            labels.insert(LABEL_NET_PARENT.to_string(), p.clone());
        }
        let body = NetworkCreateRequest {
            name: spec.name.clone(),
            driver: Some(spec.driver.clone()),
            options: (!options.is_empty()).then_some(options),
            ipam,
            labels: Some(labels),
            ..Default::default()
        };
        docker
            .create_network(body)
            .await
            .map_err(|e| AppsError::DockerFailed(format!("create network '{}': {e}", spec.name)))?;

        let mut f = load_networks();
        f.networks.retain(|n| n.name != spec.name);
        f.networks.push(spec);
        save_networks(&f).await
    }

    /// Remove a managed network. Refuses while containers are attached.
    pub async fn network_remove(&self, name: &str) -> Result<(), AppsError> {
        self.require_ready().await?;
        let docker = self.docker()?;
        if let Ok(ni) = docker
            .inspect_network(name, None::<InspectNetworkOptions>)
            .await
        {
            if ni.containers.map(|c| !c.is_empty()) == Some(true) {
                return Err(invalid_net(format!(
                    "network '{name}' is in use by attached containers"
                )));
            }
            docker
                .remove_network(name)
                .await
                .map_err(|e| AppsError::DockerFailed(format!("remove network '{name}': {e}")))?;
        }
        // Drop the persisted spec whether or not Docker still had it.
        let mut f = load_networks();
        let before = f.networks.len();
        f.networks.retain(|n| n.name != name);
        if f.networks.len() != before {
            save_networks(&f).await?;
        }
        Ok(())
    }

    /// Resolve a network name to its spec — persisted first, else a
    /// pre-existing (unmanaged) Docker network. Errors if neither.
    async fn resolve_managed_network(&self, name: &str) -> Result<ManagedNetwork, AppsError> {
        if let Some(spec) = load_networks()
            .networks
            .into_iter()
            .find(|n| n.name == name)
        {
            return Ok(spec);
        }
        let ni = self
            .docker()?
            .inspect_network(name, None::<InspectNetworkOptions>)
            .await
            .map_err(|_| invalid_net(format!("network '{name}' does not exist")))?;
        Ok(ManagedNetwork {
            name: name.to_string(),
            driver: ni.driver.unwrap_or_default(),
            parent: ni.options.as_ref().and_then(|o| o.get("parent")).cloned(),
            subnet: ni
                .ipam
                .as_ref()
                .and_then(|i| i.config.as_ref())
                .and_then(|c| c.first())
                .and_then(|c| c.subnet.clone()),
            gateway: None,
            ip_range: None,
            vlan: None,
            host_shim: false,
            shim_ip: None,
        })
    }

    /// Boot reconcile: recreate persisted managed networks missing from
    /// Docker; skip (warn) any whose parent interface has vanished.
    /// No-op when Docker is off or there's nothing persisted.
    pub async fn reconcile_networks(&self, host_ifaces: Vec<IfaceInfo>) {
        if !self.is_enabled() || !self.is_docker_ready().await {
            return;
        }
        let persisted = load_networks().networks;
        if persisted.is_empty() {
            return;
        }
        let docker = match self.docker() {
            Ok(d) => d,
            Err(_) => return,
        };
        let docker_names: Vec<String> = docker
            .list_networks(None::<ListNetworksOptions>)
            .await
            .map(|v| v.into_iter().filter_map(|n| n.name).collect())
            .unwrap_or_default();
        let iface_names: Vec<String> = host_ifaces.iter().map(|i| i.name.clone()).collect();
        let plan = reconcile_plan(&persisted, &docker_names, &iface_names);
        for name in &plan.skipped_missing_parent {
            warn!("apps: managed network '{name}' parent interface is gone; not recreating");
        }
        for name in plan.to_create {
            if let Some(spec) = persisted.iter().find(|n| n.name == name).cloned()
                && let Err(e) = self.network_create(spec, &host_ifaces).await
            {
                warn!("apps: failed to reconcile network '{name}': {e}");
            }
        }
    }

    // ── Enable/Disable ──────────────────────────────────────

    pub fn is_enabled(&self) -> bool {
        Path::new(STATE_PATH).exists()
    }

    pub fn load_config() -> AppsConfig {
        match Self::load_config_strict() {
            Ok(config) => config,
            Err(error) => {
                warn!("apps config failed to load: {error} — using defaults");
                AppsConfig::default()
            }
        }
    }

    /// Load persisted app storage paths without silently replacing unreadable
    /// or corrupt state. Destructive dependency checks use this to fail closed.
    pub fn load_config_strict() -> Result<AppsConfig, AppsError> {
        let content = match std::fs::read_to_string(STATE_PATH) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(AppsConfig::default());
            }
            Err(error) => return Err(AppsError::Io(error)),
        };
        serde_json::from_str(&content)
            .map_err(|error| AppsError::CommandFailed(format!("parse {STATE_PATH}: {error}")))
    }

    async fn save_config(config: &AppsConfig) -> Result<(), AppsError> {
        let json = serde_json::to_string_pretty(config)
            .map_err(|e| AppsError::CommandFailed(e.to_string()))?;
        tokio::fs::write(STATE_PATH, json).await?;
        Ok(())
    }

    async fn remove_config(path: &Path) -> Result<(), AppsError> {
        match tokio::fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(AppsError::Io(error)),
        }
    }

    pub async fn enable(&self, req: EnableAppsRequest) -> Result<(), AppsError> {
        let config_guard = self.config_mutations.lock().await;
        if self.is_enabled() {
            return Err(AppsError::AlreadyEnabled);
        }

        // Configure Docker data-root on bcachefs before recording the runtime
        // as enabled or starting Docker. Existing data must fail closed.
        let storage_path = configure_docker_data_root(req.filesystem.as_deref()).await?;
        let appdata_path = match fs_root_segment(&storage_path) {
            Some(fs_name) => match setup_appdata_storage(fs_name).await {
                Ok(path) => Some(path),
                Err(error) => {
                    warn!("appdata setup failed: {error} — /appdata binds won't resolve");
                    None
                }
            },
            None => None,
        };
        let config = AppsConfig {
            enabled: true,
            storage_path: Some(storage_path),
            appdata_path,
        };
        Self::save_config(&config).await?;

        // Start Docker via systemd
        run_cmd("systemctl", &["start", DOCKER_SERVICE]).await?;
        drop(config_guard);

        info!("Apps runtime enabled — Docker starting");

        // Bootstrap in background
        tokio::spawn(async move {
            // Wait for Docker to be ready (up to 30s). Track the last
            // failure reason so the "didn't become ready" log can say
            // *why* (permission denied, connection refused, etc.) instead
            // of just timing out silently.
            let mut ready = false;
            let mut last_err: Option<String> = None;
            for _ in 0..15 {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                match Docker::connect_with_unix_defaults() {
                    Ok(docker) => match docker.ping().await {
                        Ok(_) => {
                            ready = true;
                            break;
                        }
                        Err(e) => last_err = Some(format!("ping: {e}")),
                    },
                    Err(e) => last_err = Some(format!("connect: {e}")),
                }
            }

            if !ready {
                error!(
                    "Docker did not become ready within 30s — last error: {}",
                    last_err.unwrap_or_else(|| "(no error captured)".into())
                );
                return;
            }

            // Create compose directory. A failure here means every
            // subsequent compose-app deploy will hit a confusing
            // "no such directory" error — the root cause needs to be
            // visible *now*, in the bootstrap log.
            if let Err(e) = tokio::fs::create_dir_all(COMPOSE_DIR).await {
                error!("create_dir_all({COMPOSE_DIR}) failed: {e} — compose deploys will fail");
            }

            info!("Apps bootstrap complete");
        });

        Ok(())
    }

    pub async fn disable(&self) -> Result<(), AppsError> {
        let _config_guard = self.config_mutations.lock().await;
        if !self.is_enabled() {
            return Err(AppsError::NotEnabled);
        }
        if self
            .appdata_relocate
            .lock()
            .await
            .as_ref()
            .is_some_and(|status| status.running)
        {
            return Err(AppsError::CommandFailed(
                "cannot disable Apps while appdata relocation is running".into(),
            ));
        }

        // Stop all managed containers
        if let Ok(apps) = self.list().await {
            for app in &apps {
                if app.status == "running"
                    && let Err(e) = self.stop(&app.name).await
                {
                    warn!(
                        "failed to stop app '{}' while disabling apps: {e}",
                        app.name
                    );
                }
            }
        }

        // Stop Docker
        run_cmd("systemctl", &["stop", DOCKER_SERVICE]).await?;

        // Removing this file clears the persisted storage dependency. Report
        // failures instead of claiming Apps is disabled while Forget remains
        // blocked by the stale configuration.
        Self::remove_config(Path::new(STATE_PATH)).await?;

        info!("Apps runtime disabled — Docker stopped");
        Ok(())
    }

    // ── Status ──────────────────────────────────────────────

    pub async fn status(&self) -> AppsStatus {
        let config = Self::load_config();
        let enabled = self.is_enabled();
        let storage_path = config.storage_path.clone();
        let storage_ok = storage_path
            .as_ref()
            .map(|p| Path::new(p).is_dir() && fs_root_is_mounted(p))
            .unwrap_or(false);
        let appdata_path = config.appdata_path.clone();
        // is_dir() follows the symlink — false when /appdata dangles
        // (target filesystem unmounted) or was never set up.
        let appdata_ok = appdata_path
            .as_ref()
            .is_some_and(|path| Path::new(APPDATA_LINK).is_dir() && fs_root_is_mounted(path));

        if !enabled {
            return AppsStatus {
                enabled,
                running: false,
                app_count: 0,
                memory_bytes: None,
                storage_path,
                storage_ok,
                docker_version: None,
                disk_usage_bytes: None,
                appdata_path,
                appdata_ok,
            };
        }

        let running = self.is_docker_ready().await;
        if !running {
            return AppsStatus {
                enabled,
                running: false,
                app_count: 0,
                memory_bytes: None,
                storage_path,
                storage_ok,
                docker_version: None,
                disk_usage_bytes: None,
                appdata_path,
                appdata_ok,
            };
        }

        let (apps_result, docker_version, memory_bytes, disk_usage_bytes) = tokio::join!(
            self.list_internal(),
            self.docker_version(),
            self.total_memory_usage(),
            self.docker_disk_usage(),
        );
        let app_count = apps_result.map(|a| a.len()).unwrap_or(0);

        AppsStatus {
            enabled,
            running,
            app_count,
            memory_bytes,
            storage_path,
            storage_ok,
            docker_version,
            disk_usage_bytes,
            appdata_path,
            appdata_ok,
        }
    }

    // ── Appdata relocation (#436) ───────────────────────────

    pub async fn appdata_relocate_status(&self) -> Option<AppdataRelocateStatus> {
        self.appdata_relocate.lock().await.clone()
    }

    pub async fn active_appdata_relocation_path(&self) -> Option<String> {
        self.appdata_relocate
            .lock()
            .await
            .as_ref()
            .filter(|status| status.running)
            .map(|status| format!("/fs/{}/appdata", status.target_fs))
    }

    /// Move the appdata subvolume to another filesystem and flip the
    /// stable `/appdata` symlink. Returns immediately; poll
    /// `apps.appdata.status`. Apps that bind `/appdata` are stopped for
    /// the copy and restarted afterwards; the old copy is left in place
    /// for the operator to delete once they've verified the move.
    pub async fn appdata_relocate(&self, target_fs: &str) -> Result<(), AppsError> {
        self.require_ready().await?;
        if target_fs.is_empty() || target_fs.contains('/') || target_fs.contains("..") {
            return Err(AppsError::CommandFailed(format!(
                "invalid filesystem name '{target_fs}'"
            )));
        }
        let config = Self::load_config();
        let Some(current) = config.appdata_path.clone() else {
            return Err(AppsError::CommandFailed(
                "appdata is not set up yet — restart the engine or re-enable apps".into(),
            ));
        };
        let target_path = format!("/fs/{target_fs}/appdata");
        if target_path == current {
            return Err(AppsError::CommandFailed(format!(
                "appdata already lives on '{target_fs}'"
            )));
        }
        if !fs_root_is_mounted(&target_path) {
            return Err(AppsError::CommandFailed(format!(
                "filesystem '{target_fs}' is not mounted at /fs/{target_fs}"
            )));
        }
        // Never merge into pre-existing data — that's how copies get
        // silently interleaved and restores become guesswork.
        if Path::new(&target_path).exists() {
            return Err(AppsError::CommandFailed(format!(
                "{target_path} already exists — remove or rename it first"
            )));
        }

        let affected = self.appdata_apps().await?;
        let _config_guard = self.config_mutations.lock().await;
        let latest_config = Self::load_config_strict()?;
        if !latest_config.enabled || latest_config.appdata_path.as_deref() != Some(current.as_str())
        {
            return Err(AppsError::CommandFailed(
                "Apps configuration changed while preparing appdata relocation".into(),
            ));
        }
        if !fs_root_is_mounted(&target_path) {
            return Err(AppsError::CommandFailed(format!(
                "filesystem '{target_fs}' is no longer mounted at /fs/{target_fs}"
            )));
        }
        if Path::new(&target_path).exists() {
            return Err(AppsError::CommandFailed(format!(
                "{target_path} was created while preparing relocation"
            )));
        }
        {
            let mut status = self.appdata_relocate.lock().await;
            if status.as_ref().is_some_and(|s| s.running) {
                return Err(AppsError::CommandFailed(
                    "an appdata relocation is already running".into(),
                ));
            }
            *status = Some(AppdataRelocateStatus {
                running: true,
                phase: "stopping_apps".into(),
                target_fs: target_fs.to_string(),
                error: None,
                old_path: None,
                affected_apps: affected.iter().map(|a| a.0.clone()).collect(),
            });
        }

        info!(
            "Relocating appdata {current} -> {target_path} ({} affected apps)",
            affected.len()
        );
        let status_arc = self.appdata_relocate.clone();
        let config_mutations = self.config_mutations.clone();
        tokio::spawn(run_appdata_relocation(
            status_arc,
            config_mutations,
            current,
            target_path,
            affected,
        ));
        Ok(())
    }

    /// Apps whose bind mounts reference the stable `/appdata` path —
    /// the set that must be stopped while appdata moves. Returns
    /// `(name, kind, was_running)`.
    async fn appdata_apps(&self) -> Result<Vec<(String, String, bool)>, AppsError> {
        let mut out = Vec::new();
        for app in self.list().await? {
            let uses = if app.kind == "compose" {
                tokio::fs::read_to_string(format!("{COMPOSE_DIR}/{}/docker-compose.yml", app.name))
                    .await
                    .map(|y| y.contains(APPDATA_LINK))
                    .unwrap_or(false)
            } else {
                self.get_config(&app.name)
                    .await
                    .map(|c| {
                        c.volumes.iter().any(|v| {
                            v.host_path == APPDATA_LINK
                                || v.host_path.starts_with(&format!("{APPDATA_LINK}/"))
                        })
                    })
                    .unwrap_or(false)
            };
            if uses {
                out.push((app.name.clone(), app.kind.clone(), app.status == "running"));
            }
        }
        Ok(out)
    }

    // ── Simple app management ───────────────────────────────

    pub async fn install(&self, req: InstallAppRequest) -> Result<App, AppsError> {
        let guard = self.app_registry_read_guard().await;
        self.install_with_app_registry_guard(req, guard).await
    }

    pub async fn install_with_app_registry_guard(
        &self,
        req: InstallAppRequest,
        _guard: AppRegistryReadGuard,
    ) -> Result<App, AppsError> {
        self.install_inner(req, true).await
    }

    async fn install_inner(
        &self,
        mut req: InstallAppRequest,
        require_new_name: bool,
    ) -> Result<App, AppsError> {
        if req.registry_credential_ids.is_none() {
            req.registry_credential_ids = Some(if require_new_name {
                Vec::new()
            } else {
                load_registry_credential_ids(&req.name).await
            });
        }
        let registry_credential_ids = req
            .registry_credential_ids
            .as_deref()
            .expect("credential IDs resolved above");
        if require_new_name {
            validate_new_app_request(&req)?;
        } else {
            validate_existing_app_request(&req)?;
        }
        self.validate_registry_bindings(std::slice::from_ref(&req.image), registry_credential_ids)
            .await?;
        self.require_ready().await?;

        let cname = container_name(&req.name);

        // Capture any existing subdomain ingress BEFORE the manifest is
        // rewritten below — a reinstall (apps.update) that doesn't carry a
        // subdomain in the request should preserve the one already in place
        // rather than silently dropping the ingress. The manifest write
        // later in this fn clobbers `ingress_subdomain`, so read it now.
        let prior_subdomain = load_ingress_subdomain(&req.name).await;
        // Same for the pinned ingress upstream port — a redeploy (Pull /
        // Edit) should keep proxying to the port the operator chose, not
        // re-derive the lowest TCP port.
        let prior_ingress_port = load_ingress_host_port(&req.name).await;

        // Check if already exists
        if self.container_exists(&cname).await {
            return Err(AppsError::AppAlreadyExists(req.name));
        }

        // Resolve a requested managed network up front. A macvlan/ipvlan
        // network gives the container its own LAN IP, which is incompatible
        // with published host ports + reverse-proxy ingress (it has no
        // presence at 127.0.0.1:<port>) — reject early and skip ingress.
        // `"host"` is a sentinel for sharing the host network namespace
        // (--net=host), not a managed Docker network — handle it without a
        // net_spec lookup. Like LAN-IP, it has no presence at
        // 127.0.0.1:<port> for a per-app published mapping, so published
        // ports and reverse-proxy ingress don't apply; the container binds
        // host ports directly.
        let host_network = req.network.as_deref() == Some("host");
        let net_spec = match req
            .network
            .as_deref()
            .filter(|s| !s.is_empty() && *s != "host")
        {
            Some(name) => Some(self.resolve_managed_network(name).await?),
            None => None,
        };
        let net_driver = net_spec
            .as_ref()
            .map(|s| s.driver.as_str())
            .unwrap_or("bridge");
        let lan_ip_network = matches!(net_driver, "macvlan" | "ipvlan");
        if let Some(reason) = ingress_incompatible(net_driver, !req.ports.is_empty()) {
            return Err(invalid_net(reason));
        }
        match (&req.static_ip, &net_spec) {
            (Some(_), None) => return Err(invalid_net("static_ip requires a network")),
            (Some(ip), Some(spec)) => {
                if let Some(subnet) = &spec.subnet
                    && cidr_contains_ip(subnet, ip) != Some(true)
                {
                    return Err(invalid_net(format!(
                        "static_ip '{ip}' is not within network subnet '{subnet}'"
                    )));
                }
            }
            (None, _) => {}
        }

        // Validate bind mounts before we pull anything. Engine state and the
        // host root are blocked unconditionally; the broader allowlist only
        // applies in safe mode.
        let storage_base = Self::load_config()
            .storage_path
            .unwrap_or_else(|| "/var/lib/nasty/apps-data".to_string());
        validate_simple_volumes(&req.name, &storage_base, &req.volumes, req.allow_unsafe)?;

        // Pull the image first
        self.pull_image(&req.image, registry_credential_ids, true)
            .await?;

        // Resolve the image's runtime user → numeric uid/gid for chowning
        // auto-created volume dirs. Without this, dirs we mkdir below are
        // root-owned and a non-root container (e.g. distroless `nonroot`)
        // can't open files inside them — see haze, which crash-looped on
        // "unable to open database file" because it runs as nonroot:nonroot
        // (UID 65532) but /var/lib/haze was root-owned. Returns None when
        // the image runs as root or we can't resolve a named user.
        let chown_target = resolve_image_chown_target(&self.docker()?, &req.image).await;

        // Build port bindings — default host_port to container_port if not specified
        let used_ports = self.used_host_ports().await;
        let mut port_bindings: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
        let mut exposed_ports: Vec<String> = Vec::new();

        // Host networking publishes nothing — the container shares the
        // host namespace and binds host ports directly, so `-p` mappings
        // don't apply (Docker rejects them with --net=host).
        if !host_network {
            for p in &req.ports {
                let host_port = p.host_port.unwrap_or(p.container_port);
                if used_ports.contains(&host_port) {
                    return Err(AppsError::DockerFailed(format!(
                        "host port {} is already in use by another app",
                        host_port
                    )));
                }
                let key = format!("{}/{}", p.container_port, p.protocol.to_lowercase());
                exposed_ports.push(key.clone());
                port_bindings.insert(
                    key,
                    Some(vec![PortBinding {
                        host_ip: Some("0.0.0.0".to_string()),
                        host_port: Some(host_port.to_string()),
                    }]),
                );
            }
        }

        // Build mounts
        let storage_path = Self::load_config().storage_path;
        let mut binds = Vec::new();
        for v in &req.volumes {
            let (host_path, auto_created) = if v.host_path.is_empty() {
                // Auto-generate path under apps storage
                let base = storage_path
                    .as_deref()
                    .unwrap_or("/var/lib/nasty/apps-data");
                let path = format!("{}/{}/{}", base, req.name, v.name);
                // Ensure the directory exists. A failure here means the
                // bind-mount will land on a missing path and Docker will
                // either refuse to start the container or auto-create a
                // root-owned dir — either way, a logged failure now is
                // way easier to debug than the resulting "container
                // exits immediately" report later.
                let mut created = false;
                match tokio::fs::create_dir_all(&path).await {
                    Ok(()) => created = true,
                    Err(e) => warn!("apps volume: create_dir_all({path}) failed: {e}"),
                }
                (path, created)
            } else {
                (v.host_path.clone(), false)
            };
            // Chown the auto-created dir to the image's runtime uid:gid.
            // We deliberately skip user-supplied host_paths — the user
            // already owns those and we shouldn't mutate ownership of a
            // pre-existing path on the operator's behalf.
            if auto_created
                && let Some((uid, gid)) = chown_target
                && let Err(e) = chown_path(&host_path, uid, gid).await
            {
                warn!(
                    "apps volume: chown({host_path}, {uid}:{gid}) failed: {e} \
                     — the container may not be able to write to this volume"
                );
            }
            binds.push(format!("{}:{}:rw", host_path, v.mount_path));
        }

        // Build env
        let env: Vec<String> = req
            .env
            .iter()
            .map(|e| format!("{}={}", e.name, e.value))
            .collect();

        // Resource limits
        let nano_cpus = req.cpu_limit.as_ref().and_then(|c| parse_cpu_limit(c));
        let memory = req
            .memory_limit
            .as_ref()
            .and_then(|m| parse_memory_limit(m));

        // Build labels
        let mut labels = HashMap::new();
        labels.insert(LABEL_MANAGED.to_string(), "true".to_string());
        labels.insert(LABEL_APP_NAME.to_string(), req.name.clone());
        labels.insert(LABEL_APP_KIND.to_string(), "simple".to_string());
        if req.allow_unsafe {
            labels.insert(LABEL_APP_UNSAFE.to_string(), "true".to_string());
        }
        if let Some(spec) = &net_spec {
            labels.insert(LABEL_APP_NETWORK.to_string(), spec.name.clone());
            if let Some(ip) = req.static_ip.as_deref().filter(|s| !s.is_empty()) {
                labels.insert(LABEL_APP_NETWORK_IP.to_string(), ip.to_string());
            }
        } else if host_network {
            // Round-trip the host-network choice so Edit/Pull re-apply it.
            labels.insert(LABEL_APP_NETWORK.to_string(), "host".to_string());
        }

        // Attach to the chosen managed network (with an optional static
        // IP). Supplying endpoints_config at create time attaches the
        // container to that network instead of the default bridge.
        let networking_config = net_spec.as_ref().map(|spec| {
            let ipam_config = req
                .static_ip
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|ip| EndpointIpamConfig {
                    ipv4_address: Some(ip.to_string()),
                    ..Default::default()
                });
            let mut endpoints = HashMap::new();
            endpoints.insert(
                spec.name.clone(),
                EndpointSettings {
                    ipam_config,
                    ..Default::default()
                },
            );
            NetworkingConfig {
                endpoints_config: Some(endpoints),
            }
        });

        let host_config = HostConfig {
            port_bindings: if port_bindings.is_empty() {
                None
            } else {
                Some(port_bindings)
            },
            network_mode: host_network.then(|| "host".to_string()),
            binds: if binds.is_empty() { None } else { Some(binds) },
            nano_cpus,
            memory,
            restart_policy: Some(RestartPolicy {
                name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                maximum_retry_count: None,
            }),
            ..Default::default()
        };

        let config = ContainerCreateBody {
            image: Some(req.image.clone()),
            env: if env.is_empty() { None } else { Some(env) },
            exposed_ports: if exposed_ports.is_empty() {
                None
            } else {
                Some(exposed_ports)
            },
            labels: Some(labels),
            host_config: Some(host_config),
            networking_config,
            ..Default::default()
        };

        self.docker()?
            .create_container(
                Some(CreateContainerOptions {
                    name: Some(cname.clone()),
                    platform: String::new(),
                }),
                config,
            )
            .await?;

        self.docker()?
            .start_container(
                &cname,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await?;

        // Watch for an immediate crash loop. Without this the RPC returns
        // success the instant Docker accepts `start_container`, even when
        // the container exits 200ms later and starts cycling — the user
        // then sees "Installed" in the WebUI and only finds out the app
        // is broken by noticing the "restarting" status badge later.
        // Rolling back on early crash keeps the install transactional:
        // either it's healthy or you're back to a clean slate.
        if let Some(reason) = detect_install_crash(&self.docker()?, &cname).await {
            warn!(
                "Install '{}' crash-looped within startup grace window: {reason} — rolling back",
                req.name
            );
            let _ = self
                .docker()?
                .remove_container(
                    &cname,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await;
            return Err(AppsError::DockerFailed(format!(
                "container exited shortly after start: {reason}"
            )));
        }

        info!("Installed app '{}' (image: {})", req.name, req.image);

        // Save manifest so the app is visible even when Docker is not
        // running. Read-modify-write (not a full overwrite) so a reinstall
        // via apps.update / pull preserves engine-managed keys —
        // ingress_subdomain, startup_* — instead of dropping them.
        let manifest_result = match self
            .validate_registry_credential_ids(registry_credential_ids)
            .await
        {
            Ok(()) => {
                save_app_manifest_base(
                    &req.name,
                    &req.image,
                    req.allow_unsafe,
                    registry_credential_ids,
                )
                .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = manifest_result {
            let _ = self
                .docker()?
                .remove_container(
                    &cname,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await;
            return Err(error);
        }

        // Auto-create ingress for the first TCP port. UDP can't serve
        // HTTP (Caddy's `reverse_proxy`, like every other HTTP proxy,
        // is TCP-only), so a UDP port is never a valid ingress target
        // — picking it would publish a dead /apps/<name>/ route. If
        // the app exposes only UDP, no ingress is created; the user
        // can still reach the container directly on the LAN.
        // ...but never for a LAN-IP (macvlan/ipvlan) app: it has its own
        // address and no presence at 127.0.0.1:<port> for Caddy to proxy.
        if let Some(first_port) = (!lan_ip_network && !host_network)
            .then(|| {
                req.ports
                    .iter()
                    .find(|p| p.protocol.eq_ignore_ascii_case("tcp"))
            })
            .flatten()
        {
            // A pinned upstream port (from a prior ingress_set) wins, so a
            // redeploy keeps proxying to the operator's chosen port instead
            // of the lowest TCP port. Otherwise fall back to the first TCP
            // port's published host port.
            let host_port = if let Some(p) = prior_ingress_port {
                p
            } else if let Some(hp) = first_port.host_port {
                hp
            } else {
                // Look up the actual assigned port from Docker
                self.get_mapped_port(&cname, first_port.container_port)
                    .await
                    .unwrap_or(first_port.container_port)
            };
            // Operator can opt into subdomain mode at install time via
            // the install form's "Subdomain (optional)" field; absence
            // (None / empty) keeps path-prefix mode as the historical
            // default. Conflict detection runs upstream in
            // deploy_simple — see app_deploy.rs.
            let install_subdomain =
                resolve_ingress_subdomain(req.subdomain.as_deref(), prior_subdomain);
            let chose_subdomain = install_subdomain.is_some();
            if let Err(e) = self
                .ingress_set(SetIngressRequest {
                    name: req.name.clone(),
                    host_port,
                    subdomain: install_subdomain,
                })
                .await
            {
                warn!("Failed to auto-create ingress for '{}': {e}", req.name);
            } else if chose_subdomain {
                // Subdomain mode roots the app at `/`, so the absolute-
                // asset-path failure the probe catches can't happen. Skip
                // the probe — running it would hit the subdomain URL
                // (instead of /apps/<name>/), see an Ok answer, and waste
                // a few seconds doing nothing useful.
            } else if let Some(reason) = probe_proxy_compat(&req.name).await.broken_reason() {
                // The app's HTML emits absolute root-relative paths (e.g.
                // /assets/index.js). Loaded via /apps/<name>/, those asset
                // requests miss the proxy entirely and hit NASty's WebUI
                // SPA fallback — the user sees a blank page. Caught with
                // haze, which has no --base-path config and so can't be
                // made to work behind a path prefix. Pull the ingress so
                // the WebUI's "Open" button doesn't link to a dead page,
                // and record the reason in the manifest so the apps list
                // can surface it as a "direct-port only" hint.
                warn!(
                    "apps: '{}' is not compatible with path-prefix reverse proxy ({reason}) — \
                     removing ingress; access via the direct host port instead",
                    req.name
                );
                if let Err(e) = self.ingress_remove(&req.name).await {
                    warn!(
                        "ingress_remove({}) after proxy-compat probe failed: {e}",
                        req.name
                    );
                }
                if let Err(e) = save_proxy_disabled_reason(&req.name, &reason).await {
                    warn!(
                        "could not persist proxy_disabled_reason for '{}': {e}",
                        req.name
                    );
                }
            }
        }

        self.get(&req.name).await
    }

    pub async fn update(&self, req: InstallAppRequest) -> Result<App, AppsError> {
        let guard = self.app_registry_read_guard().await;
        self.update_with_app_registry_guard(req, guard).await
    }

    pub async fn update_with_app_registry_guard(
        &self,
        mut req: InstallAppRequest,
        _guard: AppRegistryReadGuard,
    ) -> Result<App, AppsError> {
        if req.registry_credential_ids.is_none() {
            req.registry_credential_ids = Some(load_registry_credential_ids(&req.name).await);
        }
        let registry_credential_ids = req
            .registry_credential_ids
            .as_deref()
            .expect("credential IDs resolved above");
        validate_existing_app_request(&req)?;
        self.validate_registry_bindings(std::slice::from_ref(&req.image), registry_credential_ids)
            .await?;
        self.require_ready().await?;

        let cname = container_name(&req.name);

        // Verify app exists
        if !self.container_exists(&cname).await {
            return Err(AppsError::AppNotFound(req.name));
        }

        // Stop and remove the old container
        let _ = self
            .docker()?
            .stop_container(
                &cname,
                Some(StopContainerOptions {
                    t: Some(10),
                    signal: None,
                }),
            )
            .await;
        let _ = self
            .docker()?
            .remove_container(
                &cname,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;

        // Reinstall with new config
        self.install_inner(req, false).await
    }

    pub async fn remove(&self, name: &str) -> Result<(), AppsError> {
        validate_app_name(name)?;
        self.require_ready().await?;

        let cname = container_name(name);

        // Check if it's a compose app
        let compose_dir = format!("{}/{}", COMPOSE_DIR, name);
        if Path::new(&compose_dir).join("docker-compose.yml").exists() {
            return self.compose_remove(name).await;
        }

        if !self.container_exists(&cname).await {
            return Err(AppsError::AppNotFound(name.to_string()));
        }

        // Force-remove. The previous version did a graceful `stop_container`
        // with t=10s first, but `remove_container(force: true)` already
        // does SIGKILL+remove in one call — chaining stop in front just
        // added a 10s SIGTERM grace that the user already opted out of by
        // pressing Remove (they want it gone, not gracefully shut down).
        // The webui's RPC timeout fires at ~10s, so the old code reliably
        // tripped "request timed out" toasts on every Remove of a healthy
        // container that ignores SIGTERM.
        self.docker()?
            .remove_container(
                &cname,
                Some(RemoveContainerOptions {
                    force: true,
                    v: true, // remove anonymous volumes
                    ..Default::default()
                }),
            )
            .await?;

        // Clean up ingress and manifest. ingress_remove failures get
        // logged here because an orphaned reverse-proxy entry survives
        // until the next restart and keeps proxying to a dead container.
        if let Err(e) = self.ingress_remove(name).await {
            warn!("ingress_remove({name}) failed during app removal: {e}");
        }
        let manifest_path = format!("{}/{}.json", COMPOSE_DIR, name);
        let _ = tokio::fs::remove_file(&manifest_path).await;

        info!("Removed app '{name}'");
        Ok(())
    }

    pub async fn list(&self) -> Result<Vec<App>, AppsError> {
        if self.require_ready().await.is_ok() {
            return self.list_internal().await;
        }
        // Docker not running — return offline list from filesystem
        Self::list_offline(true).await
    }

    /// Live resource usage for every NASty-managed app that has at
    /// least one running container.  Returns an entry per app, not per
    /// container — compose-app values are summed across services to
    /// match how `list` presents them.
    ///
    /// We fetch one stats frame per container with `stream=false` and
    /// `one_shot=false`, which gives a frame whose `precpu_stats` are
    /// populated by the daemon's internal sampler so CPU % is real
    /// (rather than 0 as with `one_shot=true`).  Calls are issued
    /// concurrently — Docker's stats endpoint walks cgroups on every
    /// request, so a serial loop would dominate latency once the user
    /// has more than a handful of apps installed.
    pub async fn stats(&self) -> Result<Vec<AppStats>, AppsError> {
        self.require_ready().await?;
        let docker = self.docker()?;

        // Pull running containers we manage (simple or compose).  We
        // skip non-running ones up front — stats on a stopped container
        // returns an empty frame and we'd waste a request per app.
        let mut filters = HashMap::new();
        filters.insert("status".to_string(), vec!["running".to_string()]);
        let running = docker
            .list_containers(Some(ListContainersOptions {
                all: false,
                filters: Some(filters),
                ..Default::default()
            }))
            .await?;

        // (container_id, app_name) for everything we care about.  An
        // app_name of None means the container isn't part of a NASty
        // app and we ignore it.
        let targets: Vec<(String, String)> = running
            .iter()
            .filter_map(|c| {
                let id = c.id.clone()?;
                let labels = c.labels.as_ref()?;
                let app = labels
                    .get(LABEL_APP_NAME)
                    .or_else(|| labels.get("com.docker.compose.project"))
                    .cloned()?;
                Some((id, app))
            })
            .collect();

        // Concurrent fan-out — each per-container call is independent.
        // join_all preserves order so we can zip back to app_name below.
        //
        // `one_shot: true` makes Docker emit a single frame *instantly*
        // with raw cumulative counters. The natural API (`one_shot:
        // false`) would have Docker wait internally for a second sample
        // to populate `precpu_stats` so deltas could be computed —
        // exactly the 1-2 s per call that made the WebUI's 2 s poll
        // back-to-back saturate, and made the engine look like it was
        // hung. We do the delta math ourselves by remembering the
        // previous frame per container (`prev_stats`).
        let stats_opts = StatsOptions {
            stream: false,
            one_shot: true,
        };
        let frames = futures_util::future::join_all(targets.iter().map(|(id, _)| {
            let docker = docker.clone();
            let id = id.clone();
            let opts = stats_opts.clone();
            async move {
                // The endpoint streams in general but with stream=false
                // emits exactly one frame; .next() gives us that frame.
                docker.stats(&id, Some(opts)).next().await
            }
        }))
        .await;

        // Splice in the cached previous frame's CPU counters so
        // `accumulate_stats` can compute the cpu_delta the same way it
        // always did. Then update the cache with the current frame for
        // next poll. On the first call after install there's no previous
        // frame and CPU % shows as 0 — same behaviour as the second
        // sample with `one_shot: false`.
        let mut prev_map = self.prev_stats.lock().await;
        let mut by_app: HashMap<String, AppStats> = HashMap::new();
        for ((container_id, app_name), frame) in targets.iter().zip(frames) {
            let Some(Ok(mut frame)) = frame else { continue };
            if let Some(prev) = prev_map.get(container_id)
                && let Some(prev_cpu) = prev.cpu_stats.as_ref()
            {
                // `precpu_stats` from the one_shot frame is zero; replace
                // it with the previous frame's cpu_stats so the
                // (cpu_delta / sys_delta) calculation has real numbers
                // to subtract from.
                frame.precpu_stats = Some(prev_cpu.clone());
            }
            let entry = by_app.entry(app_name.clone()).or_insert_with(|| AppStats {
                name: app_name.clone(),
                cpu_percent: 0.0,
                memory_bytes: 0,
                memory_limit_bytes: 0,
                net_rx_bytes: 0,
                net_tx_bytes: 0,
                block_read_bytes: 0,
                block_write_bytes: 0,
            });
            accumulate_stats(entry, &frame);
            prev_map.insert(container_id.clone(), frame);
        }

        // Garbage-collect cache entries for containers that are no
        // longer in the running set, so the map doesn't grow forever
        // across the lifetime of the engine as apps come and go.
        let current_ids: std::collections::HashSet<&str> =
            targets.iter().map(|(id, _)| id.as_str()).collect();
        prev_map.retain(|id, _| current_ids.contains(id.as_str()));
        drop(prev_map);

        let mut out: Vec<AppStats> = by_app.into_values().collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// List apps from on-disk state when Docker is not running.
    /// Compose apps are detected by docker-compose.yml files.
    /// Simple apps are detected by {name}.json manifest files.
    async fn list_offline(include_compose: bool) -> Result<Vec<App>, AppsError> {
        let apps_dir = std::path::Path::new(COMPOSE_DIR);
        if !apps_dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut apps = Vec::new();
        let mut entries = tokio::fs::read_dir(apps_dir)
            .await
            .map_err(|e| AppsError::CommandFailed(format!("read apps dir: {e}")))?;
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();

            if path.is_dir() {
                if !include_compose {
                    continue;
                }
                if let Err(e) = validate_app_name(&name) {
                    warn!("apps: ignoring unsafe compose directory name '{name}': {e}");
                    continue;
                }
                // Compose app: directory with docker-compose.yml
                let compose_path = path.join("docker-compose.yml");
                if compose_path.exists() {
                    let raw_inventory = tokio::fs::read_to_string(&compose_path)
                        .await
                        .ok()
                        .and_then(|content| parse_compose_inventory(&content, None));
                    let (expected_containers, images) =
                        match cached_compose_inventory(&compose_path).await {
                            Ok((expected, images, _)) => (Some(expected), images),
                            Err(error) => {
                                warn!(
                                    "apps: effective compose inventory for '{name}' failed: {error}"
                                );
                                (
                                    None,
                                    raw_inventory
                                        .map(|(_, images, _)| images)
                                        .unwrap_or_default(),
                                )
                            }
                        };
                    let image = if images.len() == 1 {
                        images[0].clone()
                    } else {
                        format!("{} images", images.len())
                    };
                    let unsafe_mode = tokio::fs::read_to_string(path.join(".nasty-meta.json"))
                        .await
                        .ok()
                        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                        .and_then(|v| v.get("allow_unsafe").and_then(|b| b.as_bool()))
                        .unwrap_or(false);
                    let proxy_disabled_reason = load_proxy_disabled_reason(&name).await;
                    apps.push(App {
                        name: name.clone(),
                        image,
                        status: "stopped".to_string(),
                        created: String::new(),
                        kind: "compose".to_string(),
                        expected_containers,
                        containers: Vec::new(),
                        ports: Vec::new(),
                        unsafe_mode,
                        proxy_disabled_reason,
                        network: None,
                        network_ip: None,
                        registry_credential_ids: load_registry_credential_ids(&name).await,
                    });
                }
            } else if path.extension().and_then(|e| e.to_str()) == Some("json") {
                // Simple app: manifest JSON. Log read/parse failures —
                // a corrupt manifest silently disappearing from the
                // app list is exactly the "I installed it, where did
                // it go" debug story we're trying to prevent.
                let content = match tokio::fs::read_to_string(&path).await {
                    Ok(c) => c,
                    Err(e) => {
                        warn!("apps: read manifest {} failed: {e}", path.display());
                        continue;
                    }
                };
                let manifest: serde_json::Value = match serde_json::from_str(&content) {
                    Ok(m) => m,
                    Err(e) => {
                        warn!("apps: parse manifest {} failed: {e}", path.display());
                        continue;
                    }
                };
                let app_name = manifest
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_string();
                let image = manifest
                    .get("image")
                    .and_then(|i| i.as_str())
                    .unwrap_or("")
                    .to_string();
                let unsafe_mode = manifest
                    .get("allow_unsafe")
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false);
                if app_name.is_empty() {
                    // No name: a compose app's settings sidecar (startup
                    // order, ingress) or an empty leftover, not a manifest.
                } else if let Err(e) = validate_app_name(&app_name) {
                    warn!(
                        "apps: ignoring unsafe app name in manifest {}: {e}",
                        path.display()
                    );
                } else {
                    let proxy_disabled_reason = manifest
                        .get("proxy_disabled_reason")
                        .and_then(|s| s.as_str())
                        .map(String::from);
                    apps.push(App {
                        name: app_name.clone(),
                        image,
                        status: "stopped".to_string(),
                        created: String::new(),
                        kind: "simple".to_string(),
                        expected_containers: Some(vec![app_name.clone()]),
                        containers: Vec::new(),
                        ports: Vec::new(),
                        unsafe_mode,
                        proxy_disabled_reason,
                        network: None,
                        network_ip: None,
                        registry_credential_ids: load_registry_credential_ids(&app_name).await,
                    });
                }
            }
        }
        apps.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(apps)
    }

    async fn list_internal(&self) -> Result<Vec<App>, AppsError> {
        // List simple apps (labeled by us)
        let mut filters = HashMap::new();
        filters.insert("label".to_string(), vec![format!("{LABEL_MANAGED}=true")]);

        let labeled = self
            .docker()?
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters),
                ..Default::default()
            }))
            .await?;

        let mut apps = Vec::new();
        let mut seen_names: std::collections::HashSet<String> = std::collections::HashSet::new();

        for c in &labeled {
            let labels = c.labels.as_ref();
            let app_name = labels
                .and_then(|l| l.get(LABEL_APP_NAME))
                .cloned()
                .unwrap_or_default();

            if let Err(e) = validate_app_name(&app_name) {
                warn!("apps: ignoring unsafe app name from Docker label '{app_name}': {e}");
                continue;
            }
            if seen_names.contains(&app_name) {
                continue;
            }
            seen_names.insert(app_name.clone());

            let kind = labels
                .and_then(|l| l.get(LABEL_APP_KIND))
                .cloned()
                .unwrap_or_else(|| "simple".to_string());
            let unsafe_mode = labels
                .and_then(|l| l.get(LABEL_APP_UNSAFE))
                .map(|v| v == "true")
                .unwrap_or(false);

            let proxy_disabled_reason = load_proxy_disabled_reason(&app_name).await;
            // Managed-network attachment: name from our label, IP from the
            // live endpoint (real assigned address) falling back to the
            // static-IP label.
            let network = labels.and_then(|l| l.get(LABEL_APP_NETWORK)).cloned();
            let network_ip = network
                .as_ref()
                .and_then(|net| {
                    c.network_settings
                        .as_ref()
                        .and_then(|ns| ns.networks.as_ref())
                        .and_then(|nets| nets.get(net))
                        .and_then(|ep| ep.ip_address.clone())
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| labels.and_then(|l| l.get(LABEL_APP_NETWORK_IP)).cloned());
            apps.push(App {
                name: app_name.clone(),
                image: c.image.as_deref().unwrap_or("").to_string(),
                status: container_status_str(c),
                created: c.created.map(chrono_from_timestamp).unwrap_or_default(),
                kind,
                expected_containers: Some(vec![app_name.clone()]),
                containers: vec![],
                ports: extract_ports(c),
                unsafe_mode,
                proxy_disabled_reason,
                network,
                network_ip,
                registry_credential_ids: load_registry_credential_ids(&app_name).await,
            });
        }

        // A managed simple app remains expected even if its Docker container was
        // removed out of band. Merge persisted manifests that live discovery missed.
        for offline in Self::list_offline(false).await? {
            if offline.kind == "simple" && seen_names.insert(offline.name.clone()) {
                apps.push(offline);
            }
        }

        // Discover compose apps from the compose directory. Once Docker is
        // live, inventory errors must fail the whole snapshot; returning a
        // partial list would make the firewall silently drop omitted ports.
        let mut entries = match tokio::fs::read_dir(COMPOSE_DIR).await {
            Ok(entries) => Some(entries),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(AppsError::Io(e)),
        };
        if let Some(entries) = entries.as_mut() {
            // One container listing for every stack, grouped by compose
            // project, instead of a Docker call per stack (#1122).
            let mut project_filter = HashMap::new();
            project_filter.insert(
                "label".to_string(),
                vec!["com.docker.compose.project".to_string()],
            );
            let mut containers_by_project = group_by_compose_project(
                self.docker()?
                    .list_containers(Some(ListContainersOptions {
                        all: true,
                        filters: Some(project_filter),
                        ..Default::default()
                    }))
                    .await?,
            );
            while let Some(entry) = entries.next_entry().await.map_err(AppsError::Io)? {
                if !entry.path().is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if seen_names.contains(&name) {
                    continue;
                }
                if let Err(e) = validate_app_name(&name) {
                    warn!("apps: ignoring unsafe compose directory name '{name}': {e}");
                    continue;
                }
                let compose_path = entry.path().join("docker-compose.yml");
                if !compose_path.exists() {
                    continue;
                }
                let (expected_containers, _, _) = cached_compose_inventory(&compose_path).await?;

                let compose_containers = containers_by_project.remove(&name).unwrap_or_default();

                // Collect all containers, ports, and derive overall status
                let mut containers = Vec::new();
                let mut all_ports = Vec::new();
                let mut any_running = false;
                let mut primary_image = String::new();
                let mut created = String::new();

                for c in &compose_containers {
                    let svc_name = c
                        .labels
                        .as_ref()
                        .and_then(|l| l.get("com.docker.compose.service"))
                        .cloned()
                        .unwrap_or_default();
                    let image = c.image.as_deref().unwrap_or("").to_string();
                    let status = container_status_str(c);

                    if primary_image.is_empty() {
                        primary_image = image.clone();
                        created = c.created.map(chrono_from_timestamp).unwrap_or_default();
                    }
                    if status == "running" {
                        any_running = true;
                    }

                    let container_id =
                        c.id.as_deref()
                            .unwrap_or("")
                            .chars()
                            .take(12)
                            .collect::<String>();
                    all_ports.extend(extract_ports(c));
                    containers.push(AppContainer {
                        name: svc_name,
                        container_id,
                        image,
                        status,
                    });
                }

                sort_and_dedup_ports(&mut all_ports);

                let overall_status = if compose_containers.is_empty() {
                    "stopped".to_string()
                } else if any_running {
                    "running".to_string()
                } else {
                    "exited".to_string()
                };

                let unsafe_mode = tokio::fs::read_to_string(entry.path().join(".nasty-meta.json"))
                    .await
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .and_then(|v| v.get("allow_unsafe").and_then(|b| b.as_bool()))
                    .unwrap_or(false);

                seen_names.insert(name.clone());
                let proxy_disabled_reason = load_proxy_disabled_reason(&name).await;
                apps.push(App {
                    name: name.clone(),
                    image: primary_image,
                    status: overall_status,
                    created,
                    kind: "compose".to_string(),
                    expected_containers: Some(expected_containers),
                    containers,
                    ports: all_ports,
                    unsafe_mode,
                    proxy_disabled_reason,
                    network: None,
                    network_ip: None,
                    registry_credential_ids: load_registry_credential_ids(&name).await,
                });
            }
        }

        Ok(apps)
    }

    pub async fn inspect(&self, name: &str) -> Result<serde_json::Value, AppsError> {
        validate_app_name(name)?;
        self.require_ready().await?;
        let cname = container_name(name);
        let info = self
            .docker()?
            .inspect_container(&cname, None)
            .await
            .map_err(|_| AppsError::AppNotFound(name.to_string()))?;
        serde_json::to_value(&info)
            .map_err(|e| AppsError::CommandFailed(format!("serialize inspect: {e}")))
    }

    pub async fn get(&self, name: &str) -> Result<App, AppsError> {
        validate_app_name(name)?;
        let apps = self.list().await?;
        apps.into_iter()
            .find(|a| a.name == name)
            .ok_or_else(|| AppsError::AppNotFound(name.to_string()))
    }

    pub async fn get_config(&self, name: &str) -> Result<AppConfig, AppsError> {
        validate_app_name(name)?;
        self.require_ready().await?;

        let cname = container_name(name);
        let info = self
            .docker()?
            .inspect_container(&cname, None)
            .await
            .map_err(|_| AppsError::AppNotFound(name.to_string()))?;

        let config = info.config.unwrap_or_default();
        let host_config = info.host_config.unwrap_or_default();
        let network_ports = info
            .network_settings
            .and_then(|ns| ns.ports)
            .unwrap_or_default();

        // Image
        let image = config.image.unwrap_or_default();

        // Parse ports — prefer network_settings.ports (has actual runtime mappings)
        // over host_config.port_bindings (may have None for auto-assigned ports)
        let mut ports = Vec::new();
        let port_source = if !network_ports.is_empty() {
            &network_ports
        } else {
            host_config.port_bindings.as_ref().unwrap_or(&network_ports)
        };
        for (key, bindings) in port_source.iter() {
            let parts: Vec<&str> = key.split('/').collect();
            let container_port: u16 = parts.first().and_then(|s| s.parse().ok()).unwrap_or(0);
            let protocol = parts
                .get(1)
                .map(|p| p.to_uppercase())
                .unwrap_or_else(|| "TCP".to_string());
            // Surface only PUBLISHED ports — those with a host binding. A
            // container that EXPOSEs a wide range (e.g. a game image's
            // 2300-2399) lists every one of those in NetworkSettings.Ports
            // with a null binding; including them floods the Edit form with
            // one row per exposed-but-unpublished port, and saving would
            // publish the whole range 1:1. EXPOSE ≠ publish.
            let Some(host_port) = bindings
                .as_ref()
                .and_then(|b| b.first())
                .and_then(|b| b.host_port.as_ref())
                .and_then(|p| p.parse::<u16>().ok())
            else {
                continue;
            };
            ports.push(AppPort {
                name: String::new(),
                container_port,
                host_port: Some(host_port),
                protocol,
            });
        }
        ports.sort_by_key(|p| p.container_port);
        // Name after sorting so the lowest published port is the "http" row.
        for (idx, p) in ports.iter_mut().enumerate() {
            p.name = if idx == 0 {
                "http".to_string()
            } else {
                format!("port-{idx}")
            };
        }

        // Parse env. The container's `Config.Env` is `image defaults
        // + values we passed at create_container` with no marker for
        // which is which — so we inspect the image's own Config.Env
        // here and tag every row that matches a default with
        // `is_image_default: true`. The WebUI then renders those rows
        // greyed out with an "Override" button instead of an "x",
        // so the user can see what the image provides and only opts
        // into overriding what they actually want to change.
        //
        // If the image inspect fails we fall back to flagging nothing
        // — the Edit form will look like the pre-fix behaviour (image
        // defaults shown as user-set), which is at worst noisy. The
        // failure is logged so it's grep-able.
        let image_env_defaults: HashMap<String, String> =
            match self.docker()?.inspect_image(&image).await {
                Ok(img) => img
                    .config
                    .and_then(|c| c.env)
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|e| {
                        e.split_once('=')
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                    })
                    .collect(),
                Err(e) => {
                    warn!(
                        "apps.get_config: image inspect for '{image}' failed: {e} \
                         — Edit will not distinguish image-default env entries"
                    );
                    HashMap::new()
                }
            };
        let env: Vec<AppEnv> = config
            .env
            .unwrap_or_default()
            .iter()
            .filter_map(|e| {
                let (k, v) = e.split_once('=')?;
                let is_image_default = image_env_defaults.get(k).map(|d| d == v).unwrap_or(false);
                Some(AppEnv {
                    name: k.to_string(),
                    value: v.to_string(),
                    is_image_default,
                })
            })
            .collect();

        // Parse volumes from binds
        let mut volumes = Vec::new();
        if let Some(ref binds) = host_config.binds {
            for (i, bind) in binds.iter().enumerate() {
                let parts: Vec<&str> = bind.splitn(3, ':').collect();
                if parts.len() >= 2 {
                    let host_path = parts[0].to_string();
                    let mount_path = parts[1].to_string();
                    let vol_name = Path::new(&host_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&format!("vol-{i}"))
                        .to_string();
                    volumes.push(AppVolume {
                        name: vol_name,
                        mount_path,
                        host_path,
                    });
                }
            }
        }

        // Resource limits
        let cpu_limit = host_config
            .nano_cpus
            .map(|n| format!("{:.1}", n as f64 / 1_000_000_000.0));
        let memory_limit = host_config.memory.and_then(|m| {
            if m <= 0 {
                None
            } else {
                Some(format_memory_limit(m as u64))
            }
        });

        let allow_unsafe = config
            .labels
            .as_ref()
            .and_then(|l| l.get(LABEL_APP_UNSAFE))
            .map(|v| v == "true")
            .unwrap_or(false);
        // Managed-network attachment + the *requested* static IP (label,
        // not the live address) so a reinstall re-applies it verbatim.
        let network = config
            .labels
            .as_ref()
            .and_then(|l| l.get(LABEL_APP_NETWORK))
            .cloned();
        let static_ip = config
            .labels
            .as_ref()
            .and_then(|l| l.get(LABEL_APP_NETWORK_IP))
            .cloned();

        Ok(AppConfig {
            name: name.to_string(),
            image,
            ports,
            env,
            volumes,
            cpu_limit,
            memory_limit,
            allow_unsafe,
            network,
            static_ip,
            subdomain: load_ingress_subdomain(name).await,
            registry_credential_ids: load_registry_credential_ids(name).await,
        })
    }

    pub async fn logs(&self, name: &str, tail: Option<u32>) -> Result<String, AppsError> {
        validate_app_name(name)?;
        self.require_ready().await?;

        let cname = container_name(name);
        let tail_str = tail.unwrap_or(100).to_string();

        let logs = self
            .docker()?
            .logs(
                &cname,
                Some(LogsOptions {
                    stdout: true,
                    stderr: true,
                    tail: tail_str,
                    ..Default::default()
                }),
            )
            .try_collect::<Vec<_>>()
            .await
            .map_err(|_| AppsError::AppNotFound(name.to_string()))?;

        let output: String = logs
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("");
        Ok(output)
    }

    /// Get logs for a specific container by ID or name (no nasty- prefix).
    pub async fn container_logs(
        &self,
        container_id: &str,
        tail: Option<u32>,
    ) -> Result<String, AppsError> {
        self.require_ready().await?;

        let tail_str = tail.unwrap_or(100).to_string();
        let logs = self
            .docker()?
            .logs(
                container_id,
                Some(LogsOptions {
                    stdout: true,
                    stderr: true,
                    tail: tail_str,
                    ..Default::default()
                }),
            )
            .try_collect::<Vec<_>>()
            .await
            .map_err(|_| AppsError::AppNotFound(container_id.to_string()))?;

        let output: String = logs
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("");
        Ok(output)
    }

    // ── Stop / Start ────────────────────────────────────────

    pub async fn stop(&self, name: &str) -> Result<(), AppsError> {
        validate_app_name(name)?;
        self.require_ready().await?;

        // Check if it's a compose app
        let compose_file = format!("{}/{}/docker-compose.yml", COMPOSE_DIR, name);
        if Path::new(&compose_file).exists() {
            let _compose_guard = self.compose_mutation_guard().await;
            let output = Command::new("docker")
                .args([
                    "compose",
                    "-f",
                    &compose_file,
                    "--project-name",
                    name,
                    "stop",
                ])
                .output()
                .await
                .map_err(|e| AppsError::CommandFailed(e.to_string()))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(AppsError::DockerFailed(stderr.to_string()));
            }
        } else {
            let cname = container_name(name);
            if !self.container_exists(&cname).await {
                return Err(AppsError::AppNotFound(name.to_string()));
            }
            self.docker()?
                .stop_container(
                    &cname,
                    Some(StopContainerOptions {
                        t: Some(10),
                        signal: None,
                    }),
                )
                .await?;
        }

        info!("Stopped app '{name}'");
        Ok(())
    }

    pub async fn start(&self, name: &str) -> Result<(), AppsError> {
        validate_app_name(name)?;
        self.require_ready().await?;

        // Check if it's a compose app
        let compose_file = format!("{}/{}/docker-compose.yml", COMPOSE_DIR, name);
        if Path::new(&compose_file).exists() {
            let _compose_guard = self.compose_mutation_guard().await;
            let output = Command::new("docker")
                .args([
                    "compose",
                    "-f",
                    &compose_file,
                    "--project-name",
                    name,
                    "start",
                ])
                .output()
                .await
                .map_err(|e| AppsError::CommandFailed(e.to_string()))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(AppsError::DockerFailed(stderr.to_string()));
            }
        } else {
            let cname = container_name(name);
            if !self.container_exists(&cname).await {
                return Err(AppsError::AppNotFound(name.to_string()));
            }
            self.docker()?
                .start_container(
                    &cname,
                    None::<bollard::query_parameters::StartContainerOptions>,
                )
                .await?;
        }

        info!("Started app '{name}'");
        Ok(())
    }

    // ── Compose app management ──────────────────────────────

    pub async fn compose_install(&self, req: InstallComposeRequest) -> Result<App, AppsError> {
        let app_registry_guard = self.app_registry_read_guard().await;
        let _compose_guard = self.compose_mutation_guard().await;
        validate_new_app_name(&req.name)?;
        let registry_credential_ids = req.registry_credential_ids.clone().unwrap_or_default();
        self.validate_registry_credential_ids(&registry_credential_ids)
            .await?;
        self.require_ready().await?;
        self.ensure_new_app_name_available(&req.name).await?;

        let project_dir = format!("{}/{}", COMPOSE_DIR, req.name);

        // Write compose file
        tokio::fs::create_dir_all(&project_dir).await?;
        if let Err(error) = self
            .begin_compose_deployment_transaction(&req.name, &app_registry_guard)
            .await
        {
            let _ = tokio::fs::remove_dir_all(&project_dir).await;
            return Err(error);
        }
        if let Err(error) = tokio::fs::write(
            format!("{}/docker-compose.yml", project_dir),
            &req.compose_file,
        )
        .await
        {
            let _ = tokio::fs::remove_dir_all(&project_dir).await;
            return Err(error.into());
        }

        // Write the project .env: managed COMPOSE_PROJECT_NAME plus the
        // operator's pasted dotenv (if any). Compose reads it from the
        // project directory automatically.
        if let Err(error) = tokio::fs::write(
            format!("{}/.env", project_dir),
            render_env_file(&req.name, req.env_file.as_deref()),
        )
        .await
        {
            let _ = tokio::fs::remove_dir_all(&project_dir).await;
            return Err(error.into());
        }

        // Validate compose file before deploying
        let compose_path = format!("{}/docker-compose.yml", project_dir);
        if let Err(e) = Self::validate_compose(&compose_path).await {
            let _ = tokio::fs::remove_dir_all(&project_dir).await;
            return Err(e);
        }

        // Pre-create missing bind-mount source dirs with the service's
        // expected ownership. Existing dirs are left alone — they go
        // through the explicit "Fix permissions" path.
        self.precreate_compose_binds(&req.compose_file).await;

        let plan = match self
            .compose_image_plan_from_path(Path::new(&compose_path), None)
            .await
        {
            Ok(plan) => plan,
            Err(error) => {
                let _ = tokio::fs::remove_dir_all(&project_dir).await;
                return Err(error);
            }
        };
        if let Err(error) = self
            .validate_registry_bindings(&plan.images, &registry_credential_ids)
            .await
        {
            let _ = tokio::fs::remove_dir_all(&project_dir).await;
            return Err(error);
        }
        for image in plan.pull_images {
            if let Err(error) = self
                .pull_image(&image, &registry_credential_ids, false)
                .await
            {
                let _ = tokio::fs::remove_dir_all(&project_dir).await;
                return Err(error);
            }
        }
        if let Err(error) = self
            .set_app_registry_credential_ids_with_guard(
                &req.name,
                &registry_credential_ids,
                &app_registry_guard,
            )
            .await
        {
            if let Err(rollback_error) = self
                .rollback_compose_deployment_transaction(&req.name, &app_registry_guard, false)
                .await
            {
                return Err(AppsError::CommandFailed(format!(
                    "persist registry bindings: {error}; rollback failed: {rollback_error}"
                )));
            }
            return Err(error);
        }
        if let Err(error) = self.sync_compose_deployment_files(&req.name).await {
            if let Err(rollback_error) = self
                .rollback_compose_deployment_transaction(&req.name, &app_registry_guard, false)
                .await
            {
                return Err(AppsError::CommandFailed(format!(
                    "sync compose transaction: {error}; rollback failed: {rollback_error}"
                )));
            }
            return Err(error);
        }

        // Images were pulled above with per-request auth. Compose must never
        // perform an implicit second pull through CLI-global credentials.
        let compose_path = format!("{}/docker-compose.yml", project_dir);
        let mut command = Command::new("docker");
        command.kill_on_drop(true).args([
            "compose",
            "-f",
            &compose_path,
            "--project-name",
            &req.name,
            "up",
            "-d",
            "--pull",
            "never",
            "--no-build",
        ]);
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(300), command.output()).await;

        let output = match result {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => {
                if let Err(rollback_error) = self
                    .rollback_compose_deployment_transaction(&req.name, &app_registry_guard, true)
                    .await
                {
                    return Err(AppsError::CommandFailed(format!(
                        "start compose: {e}; rollback failed: {rollback_error}"
                    )));
                }
                return Err(AppsError::CommandFailed(e.to_string()));
            }
            Err(_) => {
                if let Err(rollback_error) = self
                    .rollback_compose_deployment_transaction(&req.name, &app_registry_guard, true)
                    .await
                {
                    return Err(AppsError::DockerFailed(format!(
                        "docker compose timed out after 5 minutes; rollback failed: {rollback_error}"
                    )));
                }
                return Err(AppsError::DockerFailed(
                    "docker compose timed out after 5 minutes".to_string(),
                ));
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if let Err(rollback_error) = self
                .rollback_compose_deployment_transaction(&req.name, &app_registry_guard, true)
                .await
            {
                return Err(AppsError::DockerFailed(format!(
                    "{stderr}; rollback failed: {rollback_error}"
                )));
            }
            return Err(AppsError::DockerFailed(stderr.to_string()));
        }

        self.finish_compose_deployment_transaction(&req.name)
            .await?;

        if let Err(error) = self
            .refresh_compose_ingress_after_deploy(&req.name, None, false)
            .await
        {
            warn!(
                "Failed to auto-create ingress for compose app '{}': {error}",
                req.name
            );
        }

        info!("Installed compose app '{}'", req.name);
        self.get(&req.name).await
    }

    pub async fn compose_update(&self, req: InstallComposeRequest) -> Result<App, AppsError> {
        let app_registry_guard = self.app_registry_read_guard().await;
        let _compose_guard = self.compose_mutation_guard().await;
        validate_app_name(&req.name)?;
        let registry_credential_ids = match req.registry_credential_ids.clone() {
            Some(ids) => ids,
            None => load_registry_credential_ids(&req.name).await,
        };
        self.validate_registry_credential_ids(&registry_credential_ids)
            .await?;
        self.require_ready().await?;

        let project_dir = format!("{}/{}", COMPOSE_DIR, req.name);
        let compose_path = Path::new(&project_dir).join("docker-compose.yml");
        let env_path = Path::new(&project_dir).join(".env");
        if !compose_path.exists() {
            return Err(AppsError::AppNotFound(req.name));
        }
        let previous_compose = tokio::fs::read(&compose_path).await?;
        let previous_env = match tokio::fs::read(&env_path).await {
            Ok(content) => Some(content),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(AppsError::Io(error)),
        };
        let previous_registry_credential_ids =
            load_registry_credential_ids_strict(&req.name).await?;
        self.begin_compose_deployment_transaction(&req.name, &app_registry_guard)
            .await?;

        if let Err(error) = tokio::fs::write(&compose_path, &req.compose_file).await {
            self.rollback_compose_update(ComposeUpdateRollback {
                name: &req.name,
                compose_path: &compose_path,
                env_path: &env_path,
                previous_compose: &previous_compose,
                previous_env: previous_env.as_deref(),
                previous_registry_credential_ids: &previous_registry_credential_ids,
                registry_guard: &app_registry_guard,
                reapply: false,
            })
            .await;
            return Err(error.into());
        }

        // Re-render the .env so edits to the operator's dotenv take effect
        // (and clearing it drops back to the managed project-name only).
        if let Err(error) = tokio::fs::write(
            &env_path,
            render_env_file(&req.name, req.env_file.as_deref()),
        )
        .await
        {
            self.rollback_compose_update(ComposeUpdateRollback {
                name: &req.name,
                compose_path: &compose_path,
                env_path: &env_path,
                previous_compose: &previous_compose,
                previous_env: previous_env.as_deref(),
                previous_registry_credential_ids: &previous_registry_credential_ids,
                registry_guard: &app_registry_guard,
                reapply: false,
            })
            .await;
            return Err(error.into());
        }

        // Same pre-create pass as install: any newly added bind-mount
        // sources get created with the right ownership. Existing dirs
        // are untouched.
        self.precreate_compose_binds(&req.compose_file).await;

        let plan = match self.compose_image_plan_from_path(&compose_path, None).await {
            Ok(plan) => plan,
            Err(error) => {
                self.rollback_compose_update(ComposeUpdateRollback {
                    name: &req.name,
                    compose_path: &compose_path,
                    env_path: &env_path,
                    previous_compose: &previous_compose,
                    previous_env: previous_env.as_deref(),
                    previous_registry_credential_ids: &previous_registry_credential_ids,
                    registry_guard: &app_registry_guard,
                    reapply: false,
                })
                .await;
                return Err(error);
            }
        };
        if let Err(error) = self
            .validate_registry_bindings(&plan.images, &registry_credential_ids)
            .await
        {
            self.rollback_compose_update(ComposeUpdateRollback {
                name: &req.name,
                compose_path: &compose_path,
                env_path: &env_path,
                previous_compose: &previous_compose,
                previous_env: previous_env.as_deref(),
                previous_registry_credential_ids: &previous_registry_credential_ids,
                registry_guard: &app_registry_guard,
                reapply: false,
            })
            .await;
            return Err(error);
        }
        for image in plan.pull_images {
            if let Err(error) = self
                .pull_image(&image, &registry_credential_ids, false)
                .await
            {
                self.rollback_compose_update(ComposeUpdateRollback {
                    name: &req.name,
                    compose_path: &compose_path,
                    env_path: &env_path,
                    previous_compose: &previous_compose,
                    previous_env: previous_env.as_deref(),
                    previous_registry_credential_ids: &previous_registry_credential_ids,
                    registry_guard: &app_registry_guard,
                    reapply: false,
                })
                .await;
                return Err(error);
            }
        }
        if let Err(error) = self
            .set_app_registry_credential_ids_with_guard(
                &req.name,
                &registry_credential_ids,
                &app_registry_guard,
            )
            .await
        {
            self.rollback_compose_update(ComposeUpdateRollback {
                name: &req.name,
                compose_path: &compose_path,
                env_path: &env_path,
                previous_compose: &previous_compose,
                previous_env: previous_env.as_deref(),
                previous_registry_credential_ids: &previous_registry_credential_ids,
                registry_guard: &app_registry_guard,
                reapply: false,
            })
            .await;
            return Err(error);
        }
        if let Err(error) = self.sync_compose_deployment_files(&req.name).await {
            self.rollback_compose_update(ComposeUpdateRollback {
                name: &req.name,
                compose_path: &compose_path,
                env_path: &env_path,
                previous_compose: &previous_compose,
                previous_env: previous_env.as_deref(),
                previous_registry_credential_ids: &previous_registry_credential_ids,
                registry_guard: &app_registry_guard,
                reapply: false,
            })
            .await;
            return Err(error);
        }

        // Bring up only from the images authenticated and pulled above.
        // `compose_file_args` layers on the startup override when this stack
        // is NASty-managed, so `restart: "no"` is preserved across updates.
        let mut up_args = vec!["compose".to_string()];
        up_args.extend(compose_file_args(&req.name));
        up_args.extend([
            "--project-name".to_string(),
            req.name.clone(),
            "up".to_string(),
            "-d".to_string(),
            "--pull".to_string(),
            "never".to_string(),
            "--no-build".to_string(),
            "--remove-orphans".to_string(),
        ]);
        let mut command = Command::new("docker");
        command.kill_on_drop(true).args(&up_args);
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(300), command.output()).await;

        let output = match result {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => {
                self.rollback_compose_update(ComposeUpdateRollback {
                    name: &req.name,
                    compose_path: &compose_path,
                    env_path: &env_path,
                    previous_compose: &previous_compose,
                    previous_env: previous_env.as_deref(),
                    previous_registry_credential_ids: &previous_registry_credential_ids,
                    registry_guard: &app_registry_guard,
                    reapply: true,
                })
                .await;
                return Err(AppsError::CommandFailed(e.to_string()));
            }
            Err(_) => {
                self.rollback_compose_update(ComposeUpdateRollback {
                    name: &req.name,
                    compose_path: &compose_path,
                    env_path: &env_path,
                    previous_compose: &previous_compose,
                    previous_env: previous_env.as_deref(),
                    previous_registry_credential_ids: &previous_registry_credential_ids,
                    registry_guard: &app_registry_guard,
                    reapply: true,
                })
                .await;
                return Err(AppsError::DockerFailed(
                    "docker compose timed out after 5 minutes".to_string(),
                ));
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            self.rollback_compose_update(ComposeUpdateRollback {
                name: &req.name,
                compose_path: &compose_path,
                env_path: &env_path,
                previous_compose: &previous_compose,
                previous_env: previous_env.as_deref(),
                previous_registry_credential_ids: &previous_registry_credential_ids,
                registry_guard: &app_registry_guard,
                reapply: true,
            })
            .await;
            return Err(AppsError::DockerFailed(stderr.to_string()));
        }

        self.finish_compose_deployment_transaction(&req.name)
            .await?;

        if let Err(error) = self
            .refresh_compose_ingress_after_deploy(&req.name, None, true)
            .await
        {
            warn!(
                "Failed to refresh ingress for updated compose app '{}': {error}",
                req.name
            );
        }

        info!("Updated compose app '{}'", req.name);
        self.get(&req.name).await
    }

    async fn rollback_compose_update(&self, rollback: ComposeUpdateRollback<'_>) {
        let _ = (
            rollback.compose_path,
            rollback.env_path,
            rollback.previous_compose,
            rollback.previous_env,
            rollback.previous_registry_credential_ids,
        );
        if let Err(error) = self
            .rollback_compose_deployment_transaction(
                rollback.name,
                rollback.registry_guard,
                rollback.reapply,
            )
            .await
        {
            warn!(%error, app = rollback.name, "failed to roll back compose update; recovery marker retained");
        }
    }

    /// Set (or clear) NASty-managed startup ordering for a compose stack.
    /// Persists `startup_*` to the sidecar manifest; when the managed flag
    /// flips, (re)generates or removes the `restart: "no"` override and
    /// re-runs `compose up` so the running containers' restart policy
    /// converges. Order/delay-only changes are pure metadata (no Docker
    /// action). Enroll requires an authenticated, existing stack.
    pub async fn compose_set_startup(
        &self,
        name: &str,
        managed: bool,
        order: u32,
        delay_secs: u32,
    ) -> Result<(), AppsError> {
        let _app_registry_guard = self.app_registry_read_guard().await;
        let _compose_guard = self.compose_mutation_guard().await;
        validate_app_name(name)?;
        self.require_ready().await?;
        let project_dir = format!("{}/{}", COMPOSE_DIR, name);
        if !Path::new(&project_dir).join("docker-compose.yml").exists() {
            return Err(AppsError::AppNotFound(name.to_string()));
        }

        let was_managed = load_startup_config(name).await.managed;
        save_startup_config(
            name,
            StartupConfig {
                managed,
                order,
                delay_secs: delay_secs.min(MAX_STARTUP_DELAY_SECS),
            },
        )
        .await?;

        // Only a change in the managed flag needs to touch Docker — that's
        // what flips the override (and therefore the containers' restart
        // policy). Reordering / re-timing is metadata the boot path reads.
        if managed != was_managed {
            if managed {
                write_startup_override(name).await?;
            } else {
                remove_startup_override(name).await;
            }
            self.pull_due_compose_images(name).await?;
            let mut up_args = vec!["compose".to_string()];
            up_args.extend(compose_file_args(name));
            up_args.extend([
                "--project-name".to_string(),
                name.to_string(),
                "up".to_string(),
                "-d".to_string(),
                "--pull".to_string(),
                "never".to_string(),
                "--no-build".to_string(),
            ]);
            let output = Command::new("docker")
                .args(&up_args)
                .output()
                .await
                .map_err(|e| AppsError::CommandFailed(e.to_string()))?;
            if !output.status.success() {
                return Err(AppsError::DockerFailed(
                    String::from_utf8_lossy(&output.stderr).to_string(),
                ));
            }
        }

        info!(
            "Compose stack '{name}' startup: managed={managed} order={order} delay={delay_secs}s"
        );
        Ok(())
    }

    /// Startup config of every compose stack, sorted by (order, name), for
    /// the WebUI's Startup-order view. Read-only; best-effort.
    pub async fn compose_list_startup(&self) -> Vec<ComposeStartupEntry> {
        let mut out = Vec::new();
        if let Ok(mut entries) = tokio::fs::read_dir(COMPOSE_DIR).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                if !entry.path().join("docker-compose.yml").exists() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if let Err(e) = validate_app_name(&name) {
                    warn!("apps: ignoring unsafe compose directory name '{name}': {e}");
                    continue;
                }
                let cfg = load_startup_config(&name).await;
                out.push(ComposeStartupEntry {
                    name,
                    managed: cfg.managed,
                    order: cfg.order,
                    delay_secs: cfg.delay_secs,
                });
            }
        }
        out.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.name.cmp(&b.name)));
        out
    }

    pub async fn compose_remove(&self, name: &str) -> Result<(), AppsError> {
        let _compose_guard = self.compose_mutation_guard().await;
        validate_app_name(name)?;
        self.require_ready().await?;

        let project_dir = format!("{}/{}", COMPOSE_DIR, name);
        let compose_file = format!("{}/docker-compose.yml", project_dir);

        if Path::new(&compose_file).exists() {
            let output = Command::new("docker")
                .args([
                    "compose",
                    "-f",
                    &compose_file,
                    "--project-name",
                    name,
                    "down",
                    "-v",
                    "--remove-orphans",
                ])
                .output()
                .await
                .map_err(|e| AppsError::CommandFailed(e.to_string()))?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(AppsError::DockerFailed(stderr.to_string()));
            }

            let _ = tokio::fs::remove_dir_all(&project_dir).await;
        } else {
            return Err(AppsError::AppNotFound(name.to_string()));
        }

        // Drop the per-app sidecar manifest (`<name>.json`). It holds
        // ingress_subdomain + startup config (#437) and lives BESIDE the
        // project dir, so the `remove_dir_all` above doesn't catch it.
        // Without this, a stack later recreated with the same name silently
        // inherits stale startup enrollment / ingress settings. Best-effort.
        let sidecar = format!("{}/{}.json", COMPOSE_DIR, name);
        if let Err(e) = tokio::fs::remove_file(&sidecar).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            warn!("compose_remove: could not remove sidecar {sidecar}: {e}");
        }

        if let Err(e) = self.ingress_remove(name).await {
            warn!("ingress_remove({name}) failed during compose app removal: {e}");
        }

        info!("Removed compose app '{name}'");
        Ok(())
    }

    pub async fn compose_get(&self, name: &str) -> Result<ComposeContent, AppsError> {
        validate_app_name(name)?;
        let dir = format!("{}/{}", COMPOSE_DIR, name);
        let compose_file = tokio::fs::read_to_string(format!("{dir}/docker-compose.yml"))
            .await
            .map_err(|_| AppsError::AppNotFound(name.to_string()))?;
        // The .env may not exist on very old stacks; its absence just means
        // no operator env. Strip NASty's managed header before returning.
        let env_file = tokio::fs::read_to_string(format!("{dir}/.env"))
            .await
            .ok()
            .and_then(|e| extract_user_env(&e));
        Ok(ComposeContent {
            compose_file,
            env_file,
            registry_credential_ids: load_registry_credential_ids(name).await,
        })
    }

    pub async fn compose_logs(&self, name: &str, tail: Option<u32>) -> Result<String, AppsError> {
        validate_app_name(name)?;
        self.require_ready().await?;

        let project_dir = format!("{}/{}", COMPOSE_DIR, name);
        let compose_file = format!("{}/docker-compose.yml", project_dir);

        if !Path::new(&compose_file).exists() {
            return Err(AppsError::AppNotFound(name.to_string()));
        }

        let tail_str = tail.unwrap_or(100).to_string();
        let output = Command::new("docker")
            .args([
                "compose",
                "-f",
                &compose_file,
                "--project-name",
                name,
                "logs",
                "--tail",
                &tail_str,
                "--no-color",
            ])
            .output()
            .await
            .map_err(|e| AppsError::CommandFailed(e.to_string()))?;

        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    // ── Ingress management ──────────────────────────────────
    //
    // Per-app `/apps/<name>/` ingress lives in Caddy's admin-API
    // config — POST to install, DELETE by `@id` to remove.  The
    // engine doesn't keep its own source-of-truth file; what Caddy
    // has IS the truth.  See `engine/nasty-apps/src/caddy.rs`.

    /// Refresh a compose app's route after `docker compose up`. Updates retain
    /// the persisted hostname and port preference; fresh installs deliberately
    /// start in path-prefix mode and cannot inherit stale sidecar metadata.
    pub async fn refresh_compose_ingress_after_deploy(
        &self,
        name: &str,
        requested_host_port: Option<u16>,
        is_update: bool,
    ) -> Result<Option<AppIngress>, AppsError> {
        validate_app_name(name)?;
        let app = self.get(name).await?;
        let (subdomain, pinned_host_port) = if is_update {
            load_ingress_preferences_strict(name).await?
        } else {
            // A newly installed app must not inherit ingress preferences from
            // a sidecar left behind by an older app with the same name.
            save_ingress_subdomain(name, None).await?;
            save_ingress_host_port(name, None).await?;
            (None, None)
        };
        let Some(host_port) =
            resolve_ingress_port(requested_host_port, pinned_host_port, &app.ports)
        else {
            // Keep update preferences for recovery if TCP is restored, but
            // never leave Caddy forwarding the hostname to a stale port.
            CaddyApi::new()
                .remove_app_route(name)
                .await
                .map_err(AppsError::CommandFailed)?;
            return Ok(None);
        };
        if is_update
            && let Some(existing) = self
                .ingress_list()
                .await?
                .into_iter()
                .find(|ingress| ingress.name == name)
            && existing.host_port == host_port
            && existing.subdomain == subdomain
        {
            return Ok(Some(existing));
        }
        self.ingress_set(SetIngressRequest {
            name: name.to_string(),
            host_port,
            subdomain,
        })
        .await
        .map(Some)
    }

    pub async fn ingress_list(&self) -> Result<Vec<AppIngress>, AppsError> {
        let routes = CaddyApi::new()
            .list_app_routes()
            .await
            .map_err(AppsError::CommandFailed)?;
        Ok(routes
            .into_iter()
            .map(|r| AppIngress {
                path: format!("/apps/{}/", r.name),
                name: r.name,
                host_port: r.host_port,
                subdomain: r.subdomain,
            })
            .collect())
    }

    /// Every route Caddy is serving — engine-owned app ingresses plus
    /// the Caddyfile-baked WebUI / API / WS routes — for the Ingress
    /// overview page. Read-only; no per-row mutation, the operator
    /// changes app routes through `apps.ingress.set` and static routes
    /// through the NixOS config.
    pub async fn list_caddy_routes(&self) -> Result<Vec<CaddyRouteSummary>, AppsError> {
        CaddyApi::new()
            .list_all_route_summaries()
            .await
            .map_err(AppsError::CommandFailed)
    }

    /// At engine startup, push the engine-known ingress set to Caddy.
    /// Caddy's admin-API config is in-memory — on `systemctl restart
    /// caddy` (or a fresh boot where Caddy comes up before the engine
    /// has had a chance to reapply) our routes vanish.  This pass
    /// makes Docker / labelled-container state the source of truth
    /// and pushes the resulting set to Caddy.
    ///
    /// Best-effort: log and continue on failure.  Engine startup
    /// must not block on Caddy being healthy.
    pub async fn reconcile_app_routes(&self) {
        let api = CaddyApi::new();
        if let Err(e) = api.wait_ready(30).await {
            warn!(
                "apps: Caddy admin API not ready ({e}); skipping ingress \
                 reconcile — apps will keep working but `/apps/<name>/` \
                 routes won't until the next engine restart"
            );
            return;
        }

        let desired = self.compute_desired_routes().await;
        if desired.is_empty() {
            info!("apps: no ingress routes to reconcile");
            return;
        }
        info!(
            "apps: reconciling {} ingress route(s) into Caddy",
            desired.len()
        );
        if let Err(e) = api.replace_app_routes(&desired).await {
            warn!("apps: ingress reconcile failed: {e}");
        }
    }

    /// After startup, add any app route Caddy is still missing: an app
    /// whose container was down during [`Self::reconcile_app_routes`] and has
    /// no pinned port gets its route once Docker publishes one (#1135).
    ///
    /// Additive only. It never removes or rewrites a route, so an app that
    /// was stopped on purpose, or one whose route the operator just changed,
    /// is left alone. Returns how many routes it added.
    pub async fn add_missing_app_routes(&self) -> usize {
        let api = CaddyApi::new();
        let existing = match api.list_app_routes().await {
            Ok(existing) => existing,
            Err(e) => {
                warn!("apps: ingress follow-up skipped, cannot list Caddy routes: {e}");
                return 0;
            }
        };
        let desired = self.compute_desired_routes().await;
        let mut added = 0;
        for route in missing_app_routes(&desired, &existing) {
            match api.set_app_route(route).await {
                Ok(()) => {
                    info!(
                        "apps: ingress follow-up added the route for '{}'",
                        route.name
                    );
                    added += 1;
                }
                Err(e) => warn!("apps: ingress follow-up: set {} failed: {e}", route.name),
            }
        }
        added
    }

    /// Source-of-truth resolver for what app ingresses should exist:
    /// ask Docker about managed-labelled containers and derive the
    /// route set from their host-port mappings.
    async fn compute_desired_routes(&self) -> Vec<AppRoute> {
        if let Ok(apps) = self.list().await {
            let mut routes = Vec::new();
            for app in apps {
                // The post-install probe disables path-prefix ingress
                // for haze-class apps that emit absolute root-path
                // assets — that's `proxy_disabled_reason` being set.
                // BUT: the reason only describes a failure in
                // path-prefix mode. If the operator later set a
                // subdomain ingress, that mode serves the app at its
                // own root and bypasses the absolute-path-asset
                // problem entirely. In that case the manifest is the
                // source of truth and the probe's verdict is stale.
                //
                // Skip the reconcile only when proxy_disabled_reason
                // is set AND the operator hasn't opted into subdomain
                // mode. Honouring a persisted subdomain here is what
                // makes "Path-prefix → subdomain later" survive a
                // reboot (issue #247): without it, the subdomain
                // disappears on every restart because the probe-set
                // reason wins over the manifest.
                let subdomain = load_ingress_subdomain(&app.name).await;
                if app.proxy_disabled_reason.is_some() && subdomain.is_none() {
                    info!(
                        "apps: '{}' has proxy_disabled_reason and no subdomain — skipping ingress reconcile",
                        app.name
                    );
                    continue;
                }
                // Prefer the operator-pinned upstream port (if still
                // published); otherwise fall back to the lowest TCP port.
                // Pinning is what stops a multi-port app's ingress from
                // re-deriving to the wrong port on every restart. A
                // container that is down publishes nothing, so then the
                // pinned port alone decides (#1135).
                let pinned = load_ingress_host_port(&app.name).await;
                let Some(port) = reconcile_ingress_port(pinned, &app.ports) else {
                    continue;
                };
                routes.push(AppRoute {
                    name: app.name,
                    host_port: port,
                    subdomain,
                });
            }
            return routes;
        }
        Vec::new()
    }

    pub async fn ingress_set(&self, req: SetIngressRequest) -> Result<AppIngress, AppsError> {
        validate_app_name(&req.name)?;
        // Treat "" as None — the WebUI submits an empty string when
        // the operator clears the field rather than omitting it.
        let subdomain = req
            .subdomain
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(ref host) = subdomain {
            validate_subdomain(host).map_err(AppsError::CommandFailed)?;
        }
        let route = AppRoute {
            name: req.name.clone(),
            host_port: req.host_port,
            subdomain: subdomain.clone(),
        };
        CaddyApi::new()
            .set_app_route(&route)
            .await
            .map_err(AppsError::CommandFailed)?;
        // Persist subdomain choice so the reconcile path
        // (engine restart) rebuilds the same Caddy shape rather than
        // silently downgrading to path-prefix mode.
        if let Err(e) = save_ingress_subdomain(&req.name, subdomain.as_deref()).await {
            warn!(
                "Could not persist ingress_subdomain for '{}': {e} — \
                 the route is set in Caddy but may revert on engine restart",
                req.name
            );
        }
        // Persist the chosen upstream port too, so the reconcile path and
        // future redeploys proxy to the same port instead of re-deriving
        // the lowest TCP port (wrong for multi-port apps).
        if let Err(e) = save_ingress_host_port(&req.name, Some(req.host_port)).await {
            warn!(
                "Could not persist ingress_host_port for '{}': {e} — \
                 the route is set in Caddy but the port may revert on engine restart",
                req.name
            );
        }
        // Switching from path-prefix to subdomain mode invalidates
        // any prior `proxy_disabled_reason` the post-install probe
        // may have recorded: that reason describes a failure in
        // path-prefix mode (absolute root-path assets that don't
        // route through `/apps/<name>/`), and subdomain mode serves
        // the app at its own root where the problem doesn't apply.
        // Clearing it here is what makes the "install with default
        // path-prefix, fail the probe, then move to subdomain"
        // workflow survive a reboot — without this, the reconcile
        // pass keeps seeing the stale reason and skipping the
        // subdomain ingress (issue #247).
        if subdomain.is_some()
            && let Err(e) = clear_proxy_disabled_reason(&req.name).await
        {
            warn!(
                "Could not clear proxy_disabled_reason for '{}': {e} — \
                 the subdomain route is set in Caddy but reconcile may \
                 still skip it on engine restart",
                req.name
            );
        }
        info!(
            "Ingress set for '{}' -> port {} (mode: {})",
            req.name,
            req.host_port,
            match subdomain {
                Some(ref h) => h.as_str(),
                None => "/apps/<name>/",
            }
        );
        Ok(AppIngress {
            path: format!("/apps/{}/", req.name),
            name: req.name,
            host_port: req.host_port,
            subdomain,
        })
    }

    pub async fn ingress_remove(&self, name: &str) -> Result<(), AppsError> {
        validate_app_name(name)?;
        // Check existence first so the API contract (404 on
        // unknown) stays the same — caddy's DELETE is idempotent
        // by design (404 → Ok).
        let existing = self.ingress_list().await?;
        if !existing.iter().any(|r| r.name == name) {
            return Err(AppsError::AppNotFound(name.to_string()));
        }
        CaddyApi::new()
            .remove_app_route(name)
            .await
            .map_err(AppsError::CommandFailed)?;
        // Clear the persisted subdomain so the next install / ingress_set
        // on the same name starts from path-prefix default rather than
        // inheriting whatever the previous tenant had.
        if let Err(e) = save_ingress_subdomain(name, None).await {
            warn!("ingress_remove: could not clear ingress_subdomain for '{name}': {e}");
        }
        if let Err(e) = save_ingress_host_port(name, None).await {
            warn!("ingress_remove: could not clear ingress_host_port for '{name}': {e}");
        }
        info!("Ingress removed for '{name}'");
        Ok(())
    }

    // ── Port conflict checking ─────────────────────────────

    pub async fn check_ports(&self, req: CheckPortsRequest) -> Vec<PortConflict> {
        let mut conflicts = Vec::new();

        // Check against other managed apps
        if let Ok(apps) = self.list_internal().await {
            for app in &apps {
                // Skip the app being updated
                if req.exclude_app.as_deref() == Some(&app.name) {
                    continue;
                }
                for p in &app.ports {
                    if req.ports.contains(&p.host_port) {
                        conflicts.push(PortConflict {
                            port: p.host_port,
                            used_by: format!("app:{}", app.name),
                        });
                    }
                }
            }
        }

        // Check against system listeners via ss
        if let Ok(listeners) = system_listeners().await {
            for (port, process) in &listeners {
                if req.ports.contains(port) {
                    // Don't double-report ports already flagged as app conflicts
                    if !conflicts.iter().any(|c| c.port == *port) {
                        conflicts.push(PortConflict {
                            port: *port,
                            used_by: process.clone(),
                        });
                    }
                }
            }
        }

        conflicts
    }

    // ── Device existence check ────────────────────────────────────

    /// Stat each requested host path; report the ones that don't exist.
    /// Cheap enough to call on every keystroke (it's just `stat(2)` per
    /// path, no Docker round-trip), so the WebUI debounces it the same
    /// way as `check_ports`. Errors other than ENOENT (permission
    /// denied, etc.) are treated as "exists" — we'd rather miss a
    /// warning than block a legitimate deploy because of a stat hiccup.
    pub async fn check_devices(&self, req: CheckDevicesRequest) -> Vec<DeviceMissing> {
        let mut missing = Vec::new();
        for raw in &req.paths {
            let path = raw.trim();
            if path.is_empty() {
                continue;
            }
            match tokio::fs::metadata(path).await {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let parent_exists = match std::path::Path::new(path).parent() {
                        Some(p) if !p.as_os_str().is_empty() => {
                            tokio::fs::metadata(p).await.is_ok()
                        }
                        _ => false,
                    };
                    missing.push(DeviceMissing {
                        path: raw.clone(),
                        parent_exists,
                    });
                }
                Err(e) => {
                    // Per the doc comment above: stat hiccups other
                    // than ENOENT are deliberately not flagged to the
                    // user (don't block a deploy on a transient
                    // permission error). But the operator should at
                    // least see WHY a path the WebUI shows as fine
                    // would fail at docker-run time — log it.
                    warn!("check_devices: stat({path}) failed: {e}; treating as existing");
                }
            }
        }
        missing
    }

    // ── Volume permission check ───────────────────────────────────

    /// Pre-deploy check: parse the compose, find every bind-mount whose
    /// host owner doesn't match its service's `user:` (or PUID/PGID env
    /// fallback), and report missing-source paths so the UI can show
    /// they'll be created with the right ownership.
    pub async fn check_volumes(&self, req: CheckVolumesRequest) -> Vec<VolumeMismatch> {
        use std::os::unix::fs::MetadataExt;
        let mut out = Vec::new();
        for bind in extract_compose_binds(&req.compose) {
            // No `user:` and no PUID — the container will run as root,
            // and root can write anywhere on the host filesystem so
            // there's nothing for us to flag.
            let expected_uid = match bind.expected_uid {
                Some(u) => u,
                None => continue,
            };
            // Engine-state / `..` / root binds are admin-policy
            // violations the user can't fix from the wizard — silently
            // skip those. Filesystem-missing failures (`/fs/<X>/…`
            // where `<X>` isn't mounted) ARE user-fixable and get
            // surfaced as a distinct mismatch below.
            let normalized = match validate_chown_target_security(&bind.host_path) {
                Ok(path) => path,
                Err(_) => continue,
            };
            let line = find_line(&req.compose, &bind.host_path);
            if validate_fs_root_mounted(&normalized.to_string_lossy()).is_err() {
                // Don't even stat() — the path's prefix is invalid and
                // would normally turn into a rootfs mkdir at deploy
                // time. Flag it as filesystem_missing so the WebUI
                // shows a hard "fix your compose" message instead of
                // the friendly "will be created" hint.
                out.push(VolumeMismatch {
                    service: bind.service,
                    host_path: bind.host_path,
                    mount_path: bind.mount_path,
                    expected_uid,
                    expected_gid: bind.expected_gid,
                    current_uid: None,
                    current_gid: None,
                    exists: false,
                    filesystem_missing: true,
                    line,
                });
                continue;
            }
            if tokio::fs::symlink_metadata(&normalized)
                .await
                .is_ok_and(|metadata| metadata.file_type().is_symlink())
            {
                continue;
            }
            match tokio::fs::metadata(&normalized).await {
                Ok(md) => {
                    let cur_uid = md.uid();
                    let cur_gid = md.gid();
                    let uid_mismatch = cur_uid != expected_uid;
                    let gid_mismatch = bind.expected_gid.is_some_and(|g| g != cur_gid);
                    if uid_mismatch || gid_mismatch {
                        out.push(VolumeMismatch {
                            service: bind.service,
                            host_path: bind.host_path,
                            mount_path: bind.mount_path,
                            expected_uid,
                            expected_gid: bind.expected_gid,
                            current_uid: Some(cur_uid),
                            current_gid: Some(cur_gid),
                            exists: true,
                            filesystem_missing: false,
                            line,
                        });
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Missing dir — the install pipeline will create
                    // and chown it. Surface as "will be created" so
                    // the user understands what'll happen.
                    out.push(VolumeMismatch {
                        service: bind.service,
                        host_path: bind.host_path,
                        mount_path: bind.mount_path,
                        expected_uid,
                        expected_gid: bind.expected_gid,
                        current_uid: None,
                        current_gid: None,
                        exists: false,
                        filesystem_missing: false,
                        line,
                    });
                }
                Err(e) => {
                    // Same rationale as check_devices: don't block a
                    // deploy on a non-ENOENT stat hiccup, but log so
                    // the operator can correlate a later docker-run
                    // permission error with the silent skip here.
                    warn!(
                        "check_volumes: stat({}) failed: {e}; skipping permission check",
                        bind.host_path
                    );
                }
            }
        }
        out
    }

    /// Chown an existing bind-mount source to (uid, gid). Optionally recursive.
    /// The RPC layer limits this root-equivalent operation to unscoped Admins;
    /// this service additionally canonicalizes the target and refuses symlinks.
    pub async fn fix_volume_perms(&self, req: FixVolumePermsRequest) -> Result<(), AppsError> {
        let target = existing_chown_target(&req.host_path)?;
        let owner = format!("{}:{}", req.uid, req.gid);
        let mut cmd = if req.recursive {
            nasty_common::priority::bulk_command("chown")
        } else {
            Command::new("chown")
        };
        cmd.args(chown_args(&owner, &target, req.recursive));
        let output = cmd
            .output()
            .await
            .map_err(|e| AppsError::CommandFailed(format!("chown: {e}")))?;
        if !output.status.success() {
            return Err(AppsError::CommandFailed(format!(
                "chown {} {}: {}",
                owner,
                target.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        info!(
            "Chowned {} to {} (recursive={})",
            target.display(),
            owner,
            req.recursive
        );
        Ok(())
    }

    /// Pre-create missing bind-mount source dirs and chown them to the
    /// service's expected user. Called from `compose_install` /
    /// `compose_update` right before `docker compose up`. Existing dirs
    /// are left alone — the explicit "Fix permissions" button is the
    /// path for those, so we never silently chown a tree the user
    /// already populated.
    async fn precreate_compose_binds(&self, yaml: &str) {
        for bind in extract_compose_binds(yaml) {
            if validate_chown_target(&bind.host_path).is_err() {
                continue;
            }
            // Skip dirs that already exist — auto-chown is "B" only.
            if tokio::fs::metadata(&bind.host_path).await.is_ok() {
                continue;
            }
            if let Err(e) = tokio::fs::create_dir_all(&bind.host_path).await {
                warn!("Failed to pre-create bind source '{}': {e}", bind.host_path);
                continue;
            }
            let (Some(uid), gid_opt) = (bind.expected_uid, bind.expected_gid) else {
                continue;
            };
            // chown to uid:gid (gid defaults to uid when compose only
            // specifies `user: 1000` — that's what Docker does, too).
            let gid = gid_opt.unwrap_or(uid);
            let owner = format!("{uid}:{gid}");
            let res = Command::new("chown")
                .arg(&owner)
                .arg(&bind.host_path)
                .output()
                .await;
            match res {
                Ok(o) if o.status.success() => {
                    info!(
                        "Pre-created '{}' owned by {} for service '{}'",
                        bind.host_path, owner, bind.service
                    );
                }
                Ok(o) => warn!(
                    "Pre-created '{}' but chown to {} failed: {}",
                    bind.host_path,
                    owner,
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
                Err(e) => warn!("chown {} {} failed: {e}", owner, bind.host_path),
            }
        }
    }

    // ── Image inspection ────────────────────────────────────

    pub async fn inspect_image(
        &self,
        image: &str,
        registry_credential_id: Option<&str>,
    ) -> Result<ImageInspectResult, AppsError> {
        let ids = registry_credential_id
            .map(|id| vec![id.to_string()])
            .unwrap_or_default();
        let use_registry_credentials = if registry_credential_id.is_some() {
            let images = [image.to_string()];
            self.validate_registry_bindings(&images, &ids).await?;
            true
        } else {
            self.registry_credentials_for_image(image, &[])
                .await?
                .is_some()
        };
        let meta = if use_registry_credentials {
            self.require_ready().await?;
            self.pull_image(image, &ids, true).await?;
            let inspected = self
                .docker()?
                .inspect_image(image)
                .await
                .map_err(|error| AppsError::DockerFailed(format!("inspect image: {error}")))?;
            let config = inspected.config.unwrap_or_default();
            let mut ports = config
                .exposed_ports
                .unwrap_or_default()
                .into_iter()
                .filter_map(|value| {
                    let (port, protocol) = value.split_once('/').unwrap_or((&value, "tcp"));
                    Some((port.parse::<u16>().ok()?, protocol.to_ascii_uppercase()))
                })
                .collect::<Vec<_>>();
            ports.sort();
            let ports = ports
                .into_iter()
                .enumerate()
                .map(|(index, (container_port, protocol))| AppPort {
                    name: if index == 0 {
                        "http".to_string()
                    } else {
                        format!("port-{index}")
                    },
                    container_port,
                    host_port: None,
                    protocol,
                })
                .collect();
            let mut volumes = config
                .volumes
                .unwrap_or_default()
                .into_iter()
                .map(|mount_path| AppVolume {
                    name: mount_path
                        .trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .filter(|name| !name.is_empty())
                        .unwrap_or("data")
                        .to_string(),
                    mount_path,
                    host_path: String::new(),
                })
                .collect::<Vec<_>>();
            volumes.sort_by(|a, b| a.mount_path.cmp(&b.mount_path));
            let parsed = parse_image_ref(image)?;
            ImageMetadata {
                ports,
                volumes,
                user: config.user.filter(|user| !user.is_empty()),
                subpath_recipe: match_subpath_recipe(
                    parsed
                        .repository
                        .strip_prefix("library/")
                        .unwrap_or(&parsed.repository),
                ),
            }
        } else {
            inspect_image_metadata(image)
                .await
                .map_err(|e| AppsError::CommandFailed(format!("image inspect failed: {e}")))?
        };
        Ok(ImageInspectResult {
            ports: meta.ports,
            volumes: meta.volumes,
            user: meta.user,
            subpath_recipe: meta.subpath_recipe,
        })
    }

    // ── Restore on boot ─────────────────────────────────────

    pub async fn restore(&self) -> Option<tokio::sync::mpsc::UnboundedReceiver<()>> {
        if !self.is_enabled() {
            return None;
        }
        let config = Self::load_config();
        if let Some(storage_path) = config.storage_path.as_deref()
            && !fs_root_is_mounted(storage_path)
        {
            error!(
                "Apps enabled but configured storage {storage_path} is not on a mounted filesystem; not starting Docker"
            );
            return None;
        }
        // Heal the stable /appdata symlink (#436). Pre-feature installs
        // have no appdata_path yet — set it up on the apps storage
        // filesystem. Never blocks the apps boot: appdata only matters
        // to apps that bind it, and a dangling symlink fails their
        // start with a clear Docker error, not a crash loop.
        {
            let fs_name = config
                .appdata_path
                .as_deref()
                .or(config.storage_path.as_deref())
                .and_then(fs_root_segment)
                .map(str::to_string);
            if let Some(fs_name) = fs_name {
                match setup_appdata_storage(&fs_name).await {
                    Ok(path) => {
                        if config.appdata_path.as_deref() != Some(path.as_str()) {
                            let _config_guard = self.config_mutations.lock().await;
                            let mut cfg = Self::load_config();
                            if !cfg.enabled {
                                return None;
                            }
                            cfg.appdata_path = Some(path);
                            if let Err(e) = Self::save_config(&cfg).await {
                                warn!("persist appdata_path failed: {e}");
                            }
                        }
                    }
                    Err(e) => {
                        warn!("appdata setup failed: {e} — /appdata binds will not resolve")
                    }
                }
            }
        }
        // #424: never start Docker against a dangling data-root symlink.
        // v0.0.10 points /var/lib/docker at the apps bcachefs FS; if that
        // FS isn't mounted/unlocked yet at boot, dockerd crash-loops on
        // `mkdir /var/lib/docker: file exists` and wedges the apps UI. The
        // enable path runs configure_docker_data_root first; this boot path
        // did not — so guard it here and surface the cause instead of
        // looping into start-limit-hit.
        //
        // This guard only covers the start *we* drive. docker.service is
        // TriggeredBy=docker.socket, so a client connecting to the socket
        // can socket-activate dockerd behind our back — that path is
        // backstopped by `ConditionPathIsDirectory=/var/lib/docker` on
        // docker.service (nixos/modules/nasty.nix), which skips the unit
        // cleanly when the symlink dangles. This log line is the operator-
        // facing half: it explains *why* (filesystem not mounted/unlocked).
        if let Err(target) = docker_data_root_status(Path::new("/var/lib/docker")) {
            error!(
                "Apps enabled but Docker data-root /var/lib/docker -> {target} does not resolve \
                 — the apps filesystem is not mounted (failed mount or still-locked encrypted FS). \
                 Not starting Docker to avoid a crash loop; unlock/mount the filesystem, then \
                 re-enable apps or reboot."
            );
            return None;
        }
        info!("Apps runtime enabled — ensuring Docker is running");
        if let Err(e) = run_cmd("systemctl", &["start", DOCKER_SERVICE]).await {
            error!("Failed to start Docker: {e}");
            return None;
        }
        self.recover_compose_deployment_transactions().await;

        // Bring up compose apps. NASty-managed stacks (#437) start in a
        // defined order with a settle delay after each; the rest keep
        // Docker's own restart-policy behavior and are nudged up here as a
        // safety net (their containers may not have restart:always, and
        // Docker has usually already started them by now anyway).
        let mut managed: Vec<(String, StartupConfig)> = Vec::new();
        let pull_deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        if let Ok(mut entries) = tokio::fs::read_dir(COMPOSE_DIR).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let compose_file = entry.path().join("docker-compose.yml");
                if !compose_file.exists() || entry.path().join(COMPOSE_TRANSACTION_FILE).exists() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if let Err(e) = validate_app_name(&name) {
                    warn!("apps: refusing to restore unsafe compose directory name '{name}': {e}");
                    continue;
                }
                let pull_budget =
                    pull_deadline.saturating_duration_since(tokio::time::Instant::now());
                if pull_budget.is_zero() {
                    warn!(
                        "Skipping registry restore pulls for compose app '{name}' after the 60s boot budget; trying locally cached images"
                    );
                } else {
                    match tokio::time::timeout(pull_budget, self.pull_due_compose_images(&name))
                        .await
                    {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => warn!(
                            "Could not restore missing images for compose app '{name}': {error}; trying locally cached images"
                        ),
                        Err(_) => warn!(
                            "Registry restore pulls reached the 60s boot budget while processing compose app '{name}'; trying locally cached images"
                        ),
                    }
                }
                let cfg = load_startup_config(&name).await;
                if cfg.managed {
                    managed.push((name, cfg));
                    continue;
                }
                info!("Restoring compose app '{name}'");
                let _ = compose_up_stack(&name).await;
            }
        }

        if !managed.is_empty() {
            // Ascending order; ties broken by name for determinism.
            managed.sort_by(|a, b| a.1.order.cmp(&b.1.order).then_with(|| a.0.cmp(&b.0)));
            // Run the ordered sequence OFF the boot path: the `apps.restore`
            // phase has a 300s budget (engine main), and deliberate settle
            // delays must never risk timing it out. Ordering is preserved
            // within the task; a stack that fails to come up is logged and
            // the sequence continues (stack 1 broken must not block 2..n).
            let (updates, receiver) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                for (name, cfg) in managed {
                    info!("Starting managed stack '{name}' (order {})", cfg.order);
                    if !compose_up_stack(&name).await {
                        // The underlying error is logged by `cmd::run`; this
                        // is the ordered-startup-context line so the operator
                        // sees which managed stack failed and that the
                        // sequence carried on.
                        warn!(
                            "Managed stack '{name}' (order {}) failed to start; continuing with the rest",
                            cfg.order
                        );
                    }
                    let _ = updates.send(());
                    if cfg.delay_secs > 0 {
                        info!(
                            "Settling {}s after '{name}' before the next stack",
                            cfg.delay_secs
                        );
                        tokio::time::sleep(std::time::Duration::from_secs(cfg.delay_secs as u64))
                            .await;
                    }
                }
                info!("Managed compose startup sequence complete");
            });
            Some(receiver)
        } else {
            None
        }
    }

    // ── Internal helpers ────────────────────────────────────

    async fn is_docker_ready(&self) -> bool {
        match self.docker() {
            Ok(d) => completes_ok_within(DOCKER_PING_TIMEOUT, d.ping()).await,
            Err(_) => false,
        }
    }

    async fn require_ready(&self) -> Result<(), AppsError> {
        if !self.is_enabled() {
            return Err(AppsError::NotEnabled);
        }
        if !self.is_docker_ready().await {
            return Err(AppsError::NotReady("Docker not responding".to_string()));
        }
        Ok(())
    }

    async fn docker_version(&self) -> Option<String> {
        let version = self.docker().ok()?.version().await.ok()?;
        version.version
    }

    async fn container_exists(&self, name: &str) -> bool {
        match self.docker() {
            Ok(d) => d.inspect_container(name, None).await.is_ok(),
            Err(_) => false,
        }
    }

    /// Collect all host ports currently in use by managed containers.
    async fn used_host_ports(&self) -> std::collections::HashSet<u16> {
        let mut used = std::collections::HashSet::new();
        if let Ok(apps) = self.list_internal().await {
            for app in &apps {
                for p in &app.ports {
                    used.insert(p.host_port);
                }
            }
        }
        used
    }

    async fn pull_image(
        &self,
        image: &str,
        registry_credential_ids: &[String],
        skip_if_present: bool,
    ) -> Result<(), AppsError> {
        let docker = self.docker()?;

        // Short-circuit when the image is already in the local store.
        // Skips a round-trip to the registry every install, lets
        // airgapped boxes install from `docker load`-imported tarballs,
        // and lets the appliance-smoke nixosTest run without network.
        if skip_if_present && docker.inspect_image(image).await.is_ok() {
            return Ok(());
        }

        let parsed = parse_image_ref(image)?;

        let options = CreateImageOptions {
            from_image: Some(parsed.from_image),
            tag: Some(parsed.reference),
            ..Default::default()
        };
        let credentials = self
            .registry_credentials_for_image(image, registry_credential_ids)
            .await?;

        docker
            .create_image(Some(options), None, credentials)
            .try_collect::<Vec<_>>()
            .await?;

        Ok(())
    }

    /// Look up the host port Docker actually assigned for a given container port.
    async fn get_mapped_port(&self, container: &str, container_port: u16) -> Option<u16> {
        let info = self
            .docker()
            .ok()?
            .inspect_container(container, None)
            .await
            .ok()?;
        let ports = info.network_settings?.ports?;
        let key = format!("{container_port}/tcp");
        let bindings = ports.get(&key)?.as_ref()?;
        bindings.first()?.host_port.as_ref()?.parse::<u16>().ok()
    }

    /// Total memory usage of Docker (daemon + containers), excluding page cache.
    /// Reads anon + kernel from cgroup memory.stat to avoid counting reclaimable
    /// filesystem cache that inflates MemoryCurrent.
    async fn total_memory_usage(&self) -> Option<u64> {
        let stat_path = "/sys/fs/cgroup/system.slice/docker.service/memory.stat";
        let content = tokio::fs::read_to_string(stat_path).await.ok()?;

        let mut anon: u64 = 0;
        let mut kernel: u64 = 0;
        for line in content.lines() {
            let mut parts = line.split_whitespace();
            match (parts.next(), parts.next()) {
                (Some("anon"), Some(v)) => anon = v.parse().unwrap_or(0),
                (Some("kernel"), Some(v)) => kernel = v.parse().unwrap_or(0),
                _ => {}
            }
        }

        let total = anon + kernel;
        if total > 0 { Some(total) } else { None }
    }

    /// Total Docker disk usage (images + containers + volumes).
    async fn docker_disk_usage(&self) -> Option<u64> {
        let df = self
            .docker()
            .ok()?
            .df(None::<bollard::query_parameters::DataUsageOptions>)
            .await
            .ok()?;
        let mut total: u64 = 0;
        if let Some(ref images) = df.image_usage {
            total += images.total_size.unwrap_or(0) as u64;
        }
        if let Some(ref volumes) = df.volume_usage {
            total += volumes.total_size.unwrap_or(0) as u64;
        }
        Some(total)
    }

    // ── Restart ──────────────────────────────────────────────

    pub async fn restart(&self, name: &str) -> Result<(), AppsError> {
        validate_app_name(name)?;
        self.require_ready().await?;

        let compose_file = format!("{}/{}/docker-compose.yml", COMPOSE_DIR, name);
        if Path::new(&compose_file).exists() {
            let _compose_guard = self.compose_mutation_guard().await;
            let output = Command::new("docker")
                .args([
                    "compose",
                    "-f",
                    &compose_file,
                    "--project-name",
                    name,
                    "restart",
                ])
                .output()
                .await
                .map_err(|e| AppsError::CommandFailed(e.to_string()))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(AppsError::DockerFailed(stderr.to_string()));
            }
        } else {
            let cname = container_name(name);
            if !self.container_exists(&cname).await {
                return Err(AppsError::AppNotFound(name.to_string()));
            }
            self.docker()?
                .restart_container(
                    &cname,
                    Some(bollard::query_parameters::RestartContainerOptions {
                        t: Some(10),
                        signal: None,
                    }),
                )
                .await?;
        }

        info!("Restarted app '{name}'");
        Ok(())
    }

    // ── Pull (update image) ─────────────────────────────────

    pub async fn pull(&self, name: &str) -> Result<App, AppsError> {
        let guard = self.app_registry_read_guard().await;
        self.pull_with_app_registry_guard(name, guard).await
    }

    pub async fn pull_with_app_registry_guard(
        &self,
        name: &str,
        _guard: AppRegistryReadGuard,
    ) -> Result<App, AppsError> {
        self.pull_inner(name, true).await
    }

    /// Recreate an app after its image was already pulled by a streaming caller.
    pub async fn recreate_after_pull(&self, name: &str) -> Result<App, AppsError> {
        let guard = self.app_registry_read_guard().await;
        self.recreate_after_pull_with_app_registry_guard(name, guard)
            .await
    }

    pub async fn recreate_after_pull_with_app_registry_guard(
        &self,
        name: &str,
        _guard: AppRegistryReadGuard,
    ) -> Result<App, AppsError> {
        self.pull_inner(name, false).await
    }

    async fn pull_inner(&self, name: &str, pull_images: bool) -> Result<App, AppsError> {
        validate_app_name(name)?;
        self.require_ready().await?;

        let compose_file = format!("{}/{}/docker-compose.yml", COMPOSE_DIR, name);
        if Path::new(&compose_file).exists() {
            let _compose_guard = self.compose_mutation_guard().await;
            let credential_ids = load_registry_credential_ids(name).await;
            self.validate_registry_credential_ids(&credential_ids)
                .await?;
            let (_, images, _) =
                effective_compose_inventory(Path::new(&compose_file), None).await?;
            self.validate_registry_bindings(&images, &credential_ids)
                .await?;
            if pull_images {
                for image in images {
                    self.pull_image(&image, &credential_ids, false).await?;
                }
            }

            let up = Command::new("docker")
                .args([
                    "compose",
                    "-f",
                    &compose_file,
                    "--project-name",
                    name,
                    "up",
                    "-d",
                    "--pull",
                    "never",
                    "--no-build",
                    "--remove-orphans",
                ])
                .output()
                .await
                .map_err(|e| AppsError::CommandFailed(e.to_string()))?;
            if !up.status.success() {
                let stderr = String::from_utf8_lossy(&up.stderr);
                return Err(AppsError::DockerFailed(stderr.to_string()));
            }

            info!("Pulled latest images for compose app '{name}'");
        } else {
            let cname = container_name(name);
            let info = self
                .docker()?
                .inspect_container(&cname, None)
                .await
                .map_err(|_| AppsError::AppNotFound(name.to_string()))?;
            let image = info.config.and_then(|c| c.image).unwrap_or_default();
            if image.is_empty() {
                return Err(AppsError::DockerFailed(
                    "container has no image".to_string(),
                ));
            }

            // Pull latest
            let credential_ids = load_registry_credential_ids(name).await;
            self.validate_registry_bindings(std::slice::from_ref(&image), &credential_ids)
                .await?;
            if pull_images {
                self.pull_image(&image, &credential_ids, false).await?;
            }

            // Recreate container with same config but new image
            // Stop + remove + start from the pulled image
            let _ = self
                .docker()?
                .stop_container(
                    &cname,
                    Some(StopContainerOptions {
                        t: Some(10),
                        signal: None,
                    }),
                )
                .await;
            // We need the full config to recreate — get_config then re-install
            let config = self.get_config(name).await?;
            let _ = self
                .docker()?
                .remove_container(
                    &cname,
                    Some(RemoveContainerOptions {
                        force: true,
                        ..Default::default()
                    }),
                )
                .await;

            // Preserve subdomain mode across pull-and-reinstall. AppConfig
            // doesn't carry the ingress shape (it lives separately) so we
            // read it back from the manifest here — without this, every
            // `apps.pull` would silently downgrade a subdomain-mode ingress
            // to path-prefix.
            let existing_subdomain = load_ingress_subdomain(name).await;
            let req = InstallAppRequest {
                name: name.to_string(),
                image,
                ports: config.ports,
                env: config.env,
                volumes: config.volumes,
                cpu_limit: config.cpu_limit,
                memory_limit: config.memory_limit,
                allow_unsafe: config.allow_unsafe,
                subdomain: existing_subdomain,
                // Preserve the managed-network attachment + static IP across
                // pull-and-reinstall (else apps.pull would detach the app).
                network: config.network,
                static_ip: config.static_ip,
                registry_credential_ids: Some(config.registry_credential_ids),
            };
            return self.install_inner(req, false).await;
        }

        self.get(name).await
    }

    // ── Prune ───────────────────────────────────────────────

    pub async fn prune(&self) -> Result<PruneResult, AppsError> {
        self.require_ready().await?;

        let result = self
            .docker()?
            .prune_images(None::<bollard::query_parameters::PruneImagesOptions>)
            .await?;
        let images_removed = result.images_deleted.map(|v| v.len()).unwrap_or(0);
        let space_reclaimed = result.space_reclaimed.unwrap_or(0) as u64;

        // Also prune volumes
        let _ = self
            .docker()?
            .prune_volumes(None::<bollard::query_parameters::PruneVolumesOptions>)
            .await;

        info!(
            "Pruned {images_removed} images, reclaimed {} bytes",
            space_reclaimed
        );
        Ok(PruneResult {
            images_removed,
            space_reclaimed_bytes: space_reclaimed,
        })
    }

    // ── Compose validation ──────────────────────────────────

    /// Live-lint a compose file for the editor (#439). Two stages:
    ///
    /// 1. In-process YAML parse (`serde-saphyr`) — catches the
    ///    syntax/indentation class of error with a precise line number,
    ///    without spawning anything. Most keystrokes that break a file
    ///    break it here.
    /// 2. `docker compose config --quiet` against a temp copy — the
    ///    exact validator [`Self::validate_compose`] runs at deploy
    ///    time, so the live lint can't drift from what deploy enforces.
    ///    Skipped (with `schema_checked: false`) when the YAML doesn't
    ///    parse or the docker CLI isn't available.
    pub async fn check_compose(&self, req: CheckComposeRequest) -> CheckComposeResult {
        if req.compose.trim().is_empty() {
            return CheckComposeResult {
                schema_checked: false,
                valid: true,
                diagnostics: Vec::new(),
            };
        }

        // Stage 1: YAML syntax.
        if let Err(e) = parse_compose_yaml(&req.compose) {
            return CheckComposeResult {
                schema_checked: false,
                valid: false,
                diagnostics: vec![ComposeDiagnostic {
                    line: e.line(),
                    message: format!("YAML syntax: {e}"),
                }],
            };
        }

        // Stage 2: compose schema, via the deploy-time validator. An
        // isolated temp dir keeps `docker compose` from picking up a
        // stray `.env` and keeps concurrent checks from colliding.
        let tmp = match tempfile::tempdir() {
            Ok(t) => t,
            Err(e) => {
                warn!("check_compose: tempdir failed: {e} — skipping schema check");
                return CheckComposeResult {
                    schema_checked: false,
                    valid: true,
                    diagnostics: Vec::new(),
                };
            }
        };
        let file_path = tmp.path().join("docker-compose.yml");
        if let Err(e) = tokio::fs::write(&file_path, &req.compose).await {
            warn!("check_compose: temp write failed: {e} — skipping schema check");
            return CheckComposeResult {
                schema_checked: false,
                valid: true,
                diagnostics: Vec::new(),
            };
        }

        let output = Command::new("docker")
            .args([
                "compose",
                "-f",
                &file_path.to_string_lossy(),
                "config",
                "--quiet",
            ])
            .output()
            .await;
        match output {
            Ok(out) if out.status.success() => CheckComposeResult {
                schema_checked: true,
                valid: true,
                diagnostics: Vec::new(),
            },
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let diagnostics = parse_compose_diagnostics(&stderr, &file_path.to_string_lossy());
                CheckComposeResult {
                    schema_checked: true,
                    // A non-zero exit with all-noise stderr still means invalid.
                    valid: false,
                    diagnostics,
                }
            }
            Err(e) => {
                // docker CLI not present (apps disabled) — YAML stage
                // already passed, report that much honestly.
                info!("check_compose: docker unavailable ({e}) — YAML-only check");
                CheckComposeResult {
                    schema_checked: false,
                    valid: true,
                    diagnostics: Vec::new(),
                }
            }
        }
    }

    async fn validate_compose(compose_file_path: &str) -> Result<(), AppsError> {
        let output = Command::new("docker")
            .args(["compose", "-f", compose_file_path, "config", "--quiet"])
            .output()
            .await
            .map_err(|e| AppsError::CommandFailed(e.to_string()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(AppsError::DockerFailed(format!(
                "invalid compose file: {stderr}"
            )));
        }
        Ok(())
    }

    // ── Container exec ──────────────────────────────────────

    /// Return the docker exec command string for a given app.
    /// The WebUI can use this to pre-fill the Terminal page.
    pub async fn exec_command(&self, name: &str) -> Result<String, AppsError> {
        validate_app_name(name)?;
        let compose_file = format!("{}/{}/docker-compose.yml", COMPOSE_DIR, name);
        let container = if Path::new(&compose_file).exists() {
            // Look up the first running container in the compose project
            let output = Command::new("docker")
                .args([
                    "compose",
                    "-f",
                    &compose_file,
                    "--project-name",
                    name,
                    "ps",
                    "-q",
                ])
                .output()
                .await
                .map_err(|e| AppsError::CommandFailed(e.to_string()))?;
            let id = String::from_utf8_lossy(&output.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if id.is_empty() {
                return Err(AppsError::DockerFailed(
                    "no running containers in this app".to_string(),
                ));
            }
            id
        } else {
            container_name(name)
        };

        // Probe for an available shell
        match find_container_shell(&container).await {
            Some(shell) => Ok(format!("docker exec -it {} {}", container, shell)),
            None => Err(AppsError::DockerFailed(
                "this container has no shell (scratch/distroless image)".to_string(),
            )),
        }
    }
}

// ── Helpers ─────────────────────────────────────────────────────

async fn completes_ok_within<F, T, E>(limit: Duration, operation: F) -> bool
where
    F: Future<Output = Result<T, E>>,
{
    matches!(tokio::time::timeout(limit, operation).await, Ok(Ok(_)))
}

/// Container name for simple apps: "nasty-{name}"
fn container_name(app_name: &str) -> String {
    format!("nasty-{app_name}")
}

async fn run_cmd(cmd: &str, args: &[&str]) -> Result<(), AppsError> {
    let output = Command::new(cmd)
        .args(args)
        .output()
        .await
        .map_err(|e| AppsError::CommandFailed(format!("{cmd}: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppsError::CommandFailed(format!("{cmd}: {stderr}")));
    }
    Ok(())
}

async fn run_bulk_cmd(cmd: &str, args: &[&str]) -> Result<(), AppsError> {
    let output = nasty_common::priority::bulk_command(cmd)
        .args(args)
        .output()
        .await
        .map_err(|e| AppsError::CommandFailed(format!("{cmd}: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(AppsError::CommandFailed(format!("{cmd}: {stderr}")));
    }
    Ok(())
}

/// Probe a running container for an available shell.
/// Returns None if the container has no shell (scratch/distroless images).
async fn find_container_shell(container: &str) -> Option<&'static str> {
    for shell in ["/bin/bash", "/bin/sh", "/bin/ash"] {
        let result = Command::new("docker")
            .args(["exec", container, "test", "-x", shell])
            .output()
            .await;
        if let Ok(output) = result
            && output.status.success()
        {
            return Some(match shell {
                "/bin/bash" => "/bin/bash",
                "/bin/ash" => "/bin/ash",
                _ => "/bin/sh",
            });
        }
    }
    None
}

/// One row parsed from `ss -tlnp` output.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SsListener {
    pub port: u16,
    pub process: String,
}

/// Parse a single non-header line of `ss -tlnp` output. The header
/// row and any line that doesn't carry a parseable `host:port` are
/// returned as `None`. Format example:
///
///   `LISTEN 0 4096 0.0.0.0:443 0.0.0.0:* users:(("nginx",pid=1753,fd=6))`
///
/// We name the columns we care about (local addr, users blob) rather
/// than accessing `fields[3]` and `fields[5]` positionally — that way
/// an `ss` column reorder in a future iproute2 release fails this
/// unit test instead of silently breaking port-conflict detection.
pub(crate) fn parse_ss_listener_line(line: &str) -> Option<SsListener> {
    let mut fields = line.split_whitespace();
    let _state = fields.next()?; // "LISTEN"
    let _recv_q = fields.next()?;
    let _send_q = fields.next()?;
    let local = fields.next()?; // local address:port
    let _peer = fields.next()?; // peer address:port

    // Local can be "0.0.0.0:443", "[::]:443", "*:443", "127.0.0.1:8080", etc.
    let port: u16 = local.rsplit(':').next()?.parse().ok()?;

    // Users blob looks like `users:(("nginx",pid=1753,fd=6))`. Some lines
    // have no `users:` column (e.g. when `ss` is run without enough
    // privilege to peek at PIDs); fall back to "unknown".
    let process = fields
        .next()
        .and_then(|users| users.split('"').nth(1))
        .unwrap_or("unknown")
        .to_string();

    Some(SsListener { port, process })
}

/// Query system TCP listeners via `ss -tlnp` and return (port, process_name) pairs.
async fn system_listeners() -> Result<Vec<(u16, String)>, AppsError> {
    let output = Command::new("ss")
        .args(["-tlnp"])
        .output()
        .await
        .map_err(|e| AppsError::CommandFailed(e.to_string()))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut listeners = Vec::new();

    for line in stdout.lines().skip(1) {
        let Some(l) = parse_ss_listener_line(line) else {
            continue;
        };
        // Deduplicate (IPv4 + IPv6 both show up)
        if !listeners.iter().any(|(p, _): &(u16, String)| *p == l.port) {
            listeners.push((l.port, l.process));
        }
    }

    Ok(listeners)
}

/// Parse CPU limit string to nanoseconds.
/// Accepts: "0.5" (half core), "2" (two cores), "500m" (millicores).
fn parse_cpu_limit(s: &str) -> Option<i64> {
    if let Some(millis) = s.strip_suffix('m') {
        let m: f64 = millis.parse().ok()?;
        Some((m * 1_000_000.0) as i64)
    } else {
        let cores: f64 = s.parse().ok()?;
        Some((cores * 1_000_000_000.0) as i64)
    }
}

/// Parse memory limit string to bytes.
/// Accepts: "256m", "1g", "512M", "2G", "1073741824" (raw bytes).
fn parse_memory_limit(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (num, mult) = if let Some(n) = s.strip_suffix(['g', 'G']) {
        (n.parse::<f64>().ok()?, 1024.0 * 1024.0 * 1024.0)
    } else if let Some(n) = s.strip_suffix("Gi") {
        (n.parse::<f64>().ok()?, 1024.0 * 1024.0 * 1024.0)
    } else if let Some(n) = s.strip_suffix(['m', 'M']) {
        (n.parse::<f64>().ok()?, 1024.0 * 1024.0)
    } else if let Some(n) = s.strip_suffix("Mi") {
        (n.parse::<f64>().ok()?, 1024.0 * 1024.0)
    } else {
        (s.parse::<f64>().ok()?, 1.0)
    };
    Some((num * mult) as i64)
}

/// Format bytes as a human-readable memory limit.
fn format_memory_limit(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 && bytes.is_multiple_of(1024 * 1024 * 1024) {
        format!("{}g", bytes / (1024 * 1024 * 1024))
    } else if bytes >= 1024 * 1024 {
        format!("{}m", bytes / (1024 * 1024))
    } else {
        format!("{bytes}")
    }
}

/// Stable order for `network_list` (#1123): NASty-managed networks first,
/// then by name; each network's attached containers by name. Docker's
/// list order and the container map behind `attached_apps` are not
/// stable, so the Apps page's Networks table reshuffled on every poll.
fn sort_network_summaries(networks: &mut [NetworkSummary]) {
    for n in networks.iter_mut() {
        n.attached_apps.sort();
        n.attached_apps.dedup();
    }
    networks.sort_by(|a, b| {
        b.managed
            .cmp(&a.managed)
            .then_with(|| a.spec.name.cmp(&b.spec.name))
    });
}

/// Group containers by their `com.docker.compose.project` label, keeping
/// Docker's order within each project. Containers without the label are
/// dropped.
fn group_by_compose_project(
    containers: Vec<bollard::models::ContainerSummary>,
) -> HashMap<String, Vec<bollard::models::ContainerSummary>> {
    let mut out: HashMap<String, Vec<_>> = HashMap::new();
    for c in containers {
        let Some(project) = c
            .labels
            .as_ref()
            .and_then(|l| l.get("com.docker.compose.project"))
            .cloned()
        else {
            continue;
        };
        out.entry(project).or_default().push(c);
    }
    out
}

/// Extract host→container port mappings from a container summary.
fn extract_ports(c: &bollard::models::ContainerSummary) -> Vec<MappedPort> {
    let mut ports = Vec::new();
    if let Some(ref p) = c.ports {
        for port in p {
            if let (Some(public), Some(_)) = (port.public_port, Some(port.private_port)) {
                ports.push(MappedPort {
                    host_port: public,
                    container_port: port.private_port,
                    protocol: port
                        .typ
                        .as_ref()
                        .map(|t| format!("{:?}", t).to_lowercase())
                        .unwrap_or_else(|| "tcp".to_string()),
                });
            }
        }
    }
    sort_and_dedup_ports(&mut ports);
    ports
}

fn sort_and_dedup_ports(ports: &mut Vec<MappedPort>) {
    ports.sort_by(|a, b| {
        a.host_port
            .cmp(&b.host_port)
            .then_with(|| a.protocol.cmp(&b.protocol))
    });
    ports.dedup_by(|a, b| a.host_port == b.host_port && a.protocol == b.protocol);
}

fn container_status_str(c: &bollard::models::ContainerSummary) -> String {
    c.state
        .as_ref()
        .map(|s| format!("{:?}", s).to_lowercase())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Fold one container's stats frame into the running aggregate for its
/// app. Implements the same CPU-percent + memory-working-set + I/O
/// derivations that `docker stats` uses, so users see numbers that
/// match the CLI.
fn accumulate_stats(out: &mut AppStats, frame: &bollard::models::ContainerStatsResponse) {
    // CPU %: ((cpu_delta / system_delta) * num_cpus * 100).  num_cpus
    // falls back to percpu_usage.len() on cgroup v1 where online_cpus
    // is sometimes absent.  precpu values are zero on the first sample
    // ever taken — the result then evaluates to 0 and the next poll
    // shows a real value, which is acceptable.
    if let (Some(cpu), Some(precpu)) = (frame.cpu_stats.as_ref(), frame.precpu_stats.as_ref()) {
        let cpu_total = cpu
            .cpu_usage
            .as_ref()
            .and_then(|u| u.total_usage)
            .unwrap_or(0);
        let pre_total = precpu
            .cpu_usage
            .as_ref()
            .and_then(|u| u.total_usage)
            .unwrap_or(0);
        let sys = cpu.system_cpu_usage.unwrap_or(0);
        let pre_sys = precpu.system_cpu_usage.unwrap_or(0);
        let cpu_delta = cpu_total.saturating_sub(pre_total) as f64;
        let sys_delta = sys.saturating_sub(pre_sys) as f64;
        let num_cpus = cpu.online_cpus.unwrap_or_else(|| {
            cpu.cpu_usage
                .as_ref()
                .and_then(|u| u.percpu_usage.as_ref().map(|v| v.len() as u32))
                .unwrap_or(1)
        }) as f64;
        if cpu_delta > 0.0 && sys_delta > 0.0 {
            out.cpu_percent += (cpu_delta / sys_delta) * num_cpus * 100.0;
        }
    }

    // Memory working set: usage minus page-cache (cgroup v1 "cache" /
    // cgroup v2 "inactive_file"), matching `docker stats`. Fall back to
    // raw usage if the breakdown isn't present.
    if let Some(mem) = frame.memory_stats.as_ref() {
        let usage = mem.usage.unwrap_or(0);
        let cache_like = mem
            .stats
            .as_ref()
            .and_then(|m| m.get("inactive_file").or_else(|| m.get("cache")).copied())
            .unwrap_or(0);
        out.memory_bytes += usage.saturating_sub(cache_like);
        out.memory_limit_bytes = out.memory_limit_bytes.max(mem.limit.unwrap_or(0));
    }

    if let Some(nets) = frame.networks.as_ref() {
        for net in nets.values() {
            out.net_rx_bytes += net.rx_bytes.unwrap_or(0);
            out.net_tx_bytes += net.tx_bytes.unwrap_or(0);
        }
    }

    // cgroup v2 only populates io_service_bytes_recursive; bucket by
    // the `op` field which Docker normalises to "read" / "write".
    if let Some(blkio) = frame.blkio_stats.as_ref()
        && let Some(entries) = blkio.io_service_bytes_recursive.as_ref()
    {
        for e in entries {
            let v = e.value.unwrap_or(0);
            match e.op.as_deref() {
                Some(op) if op.eq_ignore_ascii_case("read") => out.block_read_bytes += v,
                Some(op) if op.eq_ignore_ascii_case("write") => out.block_write_bytes += v,
                _ => {}
            }
        }
    }
}

/// Convert a Unix timestamp (seconds) to a simple ISO 8601-ish string.
fn chrono_from_timestamp(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    // Return seconds since epoch — the WebUI will format it
    format!("{ts}")
}

/// Configure Docker's data-root to store images/layers on bcachefs instead of root partition.
/// Create (if needed) the appdata subvolume on `fs_name` and point the
/// stable [`APPDATA_LINK`] symlink at it (#436). A dedicated subvolume
/// — sibling of the `apps` one that holds the Docker data-root — so
/// snapshots and backup profiles capture the user's container data
/// without dragging Docker's internal state along. Returns the real
/// path.
async fn setup_appdata_storage(fs_name: &str) -> Result<String, AppsError> {
    let fs_root = format!("/fs/{fs_name}");
    if !fs_root_is_mounted(&fs_root) {
        return Err(AppsError::CommandFailed(format!(
            "filesystem '{fs_name}' is not mounted at {fs_root}"
        )));
    }
    let appdata_path = format!("/fs/{fs_name}/appdata");
    if !Path::new(&appdata_path).exists() {
        run_cmd("bcachefs", &["subvolume", "create", &appdata_path])
            .await
            .map_err(|e| AppsError::CommandFailed(format!("create appdata subvolume: {e}")))?;
        info!("Created appdata subvolume at {appdata_path}");
        // Permissive like every new subvolume/share root (#482):
        // containers run as arbitrary uids that must be able to write
        // their own data; access control lives in the protocol layer.
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) =
                tokio::fs::set_permissions(&appdata_path, std::fs::Permissions::from_mode(0o777))
                    .await
            {
                warn!("chmod 0777 {appdata_path} failed: {e}");
            }
        }
    }
    ensure_appdata_symlink(&appdata_path, Path::new(APPDATA_LINK)).await?;
    Ok(appdata_path)
}

/// Point `link` at `target`, replacing an existing symlink. Refuses to
/// touch a real (non-symlink) file or directory at the link path —
/// that could be user data we must not delete.
async fn ensure_appdata_symlink(target: &str, link: &Path) -> Result<(), AppsError> {
    if let Ok(t) = tokio::fs::read_link(link).await {
        if t.to_string_lossy() == target {
            return Ok(());
        }
        tokio::fs::remove_file(link).await.map_err(|e| {
            AppsError::CommandFailed(format!("remove old {} symlink: {e}", link.display()))
        })?;
    } else if tokio::fs::symlink_metadata(link).await.is_ok() {
        return Err(AppsError::CommandFailed(format!(
            "{} exists and is not a symlink — move it aside first",
            link.display()
        )));
    }
    tokio::fs::symlink(target, link).await.map_err(|e| {
        AppsError::CommandFailed(format!("symlink {target} -> {}: {e}", link.display()))
    })?;
    info!("Symlinked {} -> {target}", link.display());
    Ok(())
}

/// The detached appdata move (#436). Self-contained (shells out to
/// docker/cp instead of borrowing the service) because `AppsService`
/// isn't `Clone`. Order matters for crash safety: the symlink/config
/// flip happens only after a complete copy, so dying mid-copy leaves
/// the old location fully intact and the partial copy gets dropped.
async fn run_appdata_relocation(
    status: std::sync::Arc<tokio::sync::Mutex<Option<AppdataRelocateStatus>>>,
    config_mutations: std::sync::Arc<tokio::sync::Mutex<()>>,
    current: String,
    target_path: String,
    affected: Vec<(String, String, bool)>,
) {
    async fn set_phase(
        status: &std::sync::Arc<tokio::sync::Mutex<Option<AppdataRelocateStatus>>>,
        phase: &str,
    ) {
        if let Some(s) = status.lock().await.as_mut() {
            s.phase = phase.to_string();
        }
    }

    // Best-effort restart of whatever we stopped, then record failure.
    async fn fail(
        status: &std::sync::Arc<tokio::sync::Mutex<Option<AppdataRelocateStatus>>>,
        config_mutations: &std::sync::Arc<tokio::sync::Mutex<()>>,
        stopped: &[(String, String)],
        error: String,
    ) {
        error!("appdata relocation failed: {error}");
        for (name, kind) in stopped {
            let config_guard = config_mutations.lock().await;
            match AppsService::load_config_strict() {
                Ok(config) if config.enabled => {}
                Ok(_) => {
                    info!("Apps disabled during relocation; leaving stopped apps stopped");
                    break;
                }
                Err(config_error) => {
                    warn!("could not verify Apps configuration before restart: {config_error}");
                    break;
                }
            }
            if let Err(e) = appdata_start_app(name, kind).await {
                warn!("restart of '{name}' after failed relocation also failed: {e}");
            }
            drop(config_guard);
        }
        if let Some(s) = status.lock().await.as_mut() {
            s.running = false;
            s.phase = "failed".to_string();
            s.error = Some(error);
        }
    }

    let _source_mount_lease = match mounted_fs_lease(&current).await {
        Ok(lease) => lease,
        Err(error) => {
            fail(&status, &config_mutations, &[], error.to_string()).await;
            return;
        }
    };
    let _target_mount_lease = match mounted_fs_lease(&target_path).await {
        Ok(lease) => lease,
        Err(error) => {
            fail(&status, &config_mutations, &[], error.to_string()).await;
            return;
        }
    };

    let mut stopped: Vec<(String, String)> = Vec::new();
    for (name, kind, was_running) in &affected {
        if !*was_running {
            continue;
        }
        if let Err(e) = appdata_stop_app(name, kind).await {
            fail(
                &status,
                &config_mutations,
                &stopped,
                format!("stopping '{name}': {e}"),
            )
            .await;
            return;
        }
        stopped.push((name.clone(), kind.clone()));
    }

    set_phase(&status, "copying").await;
    if let Err(e) = run_cmd("bcachefs", &["subvolume", "create", &target_path]).await {
        fail(
            &status,
            &config_mutations,
            &stopped,
            format!("create target subvolume: {e}"),
        )
        .await;
        return;
    }
    {
        use std::os::unix::fs::PermissionsExt;
        let _ =
            tokio::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(0o777)).await;
    }
    // `cp -a` preserves ownership/modes/xattrs — container uids must
    // survive the move or every app hits permission errors on restart.
    if let Err(e) = run_bulk_cmd("cp", &["-a", &format!("{current}/."), &target_path]).await {
        // Drop the partial copy so a retry doesn't hit the no-merge guard.
        let _ = run_cmd("bcachefs", &["subvolume", "delete", &target_path]).await;
        fail(
            &status,
            &config_mutations,
            &stopped,
            format!("copy failed: {e}"),
        )
        .await;
        return;
    }
    if !fs_root_is_mounted(&target_path) {
        fail(
            &status,
            &config_mutations,
            &stopped,
            "target filesystem was unmounted during relocation".into(),
        )
        .await;
        return;
    }

    set_phase(&status, "switching").await;
    let config_guard = config_mutations.lock().await;
    let mut cfg = match AppsService::load_config_strict() {
        Ok(config) if config.enabled => config,
        Ok(_) => {
            if let Some(state) = status.lock().await.as_mut() {
                state.running = false;
                state.phase = "failed".to_string();
                state.error = Some("Apps runtime was disabled during relocation".to_string());
            }
            return;
        }
        Err(error) => {
            drop(config_guard);
            fail(
                &status,
                &config_mutations,
                &stopped,
                format!("verify Apps configuration before switching: {error}"),
            )
            .await;
            return;
        }
    };
    if let Err(e) = ensure_appdata_symlink(&target_path, Path::new(APPDATA_LINK)).await {
        drop(config_guard);
        fail(
            &status,
            &config_mutations,
            &stopped,
            format!("flip /appdata symlink: {e}"),
        )
        .await;
        return;
    }
    cfg.appdata_path = Some(target_path.clone());
    if let Err(e) = AppsService::save_config(&cfg).await {
        // The symlink already points at the new location; a stale
        // config would flip it back on next boot. Loud failure.
        drop(config_guard);
        fail(
            &status,
            &config_mutations,
            &stopped,
            format!(
                "persist new appdata path: {e} — /appdata points at {target_path} but the \
                 config still says {current}; a reboot will flip it back"
            ),
        )
        .await;
        return;
    }
    drop(config_guard);

    set_phase(&status, "restarting").await;
    let mut restart_errors = Vec::new();
    for (name, kind) in &stopped {
        let config_guard = config_mutations.lock().await;
        match AppsService::load_config_strict() {
            Ok(config) if config.enabled => {}
            Ok(_) => {
                info!("Apps disabled during relocation; leaving remaining apps stopped");
                break;
            }
            Err(error) => {
                restart_errors.push(format!("verify Apps configuration: {error}"));
                break;
            }
        }
        if let Err(e) = appdata_start_app(name, kind).await {
            warn!("restart of '{name}' after relocation failed: {e}");
            restart_errors.push(format!("'{name}': {e}"));
        }
        drop(config_guard);
    }

    info!("appdata relocated to {target_path}; old copy left at {current}");
    if let Some(s) = status.lock().await.as_mut() {
        s.running = false;
        s.phase = "done".to_string();
        s.old_path = Some(current);
        if !restart_errors.is_empty() {
            s.error = Some(format!(
                "moved, but some apps failed to restart: {}",
                restart_errors.join("; ")
            ));
        }
    }
}

async fn appdata_stop_app(name: &str, kind: &str) -> Result<(), AppsError> {
    if kind == "compose" {
        run_cmd(
            "docker",
            &[
                "compose",
                "-f",
                &format!("{COMPOSE_DIR}/{name}/docker-compose.yml"),
                "--project-name",
                name,
                "stop",
            ],
        )
        .await
    } else {
        run_cmd("docker", &["stop", &container_name(name)]).await
    }
}

async fn appdata_start_app(name: &str, kind: &str) -> Result<(), AppsError> {
    tokio::time::timeout(Duration::from_secs(30), async {
        if kind == "compose" {
            run_cmd(
                "docker",
                &[
                    "compose",
                    "-f",
                    &format!("{COMPOSE_DIR}/{name}/docker-compose.yml"),
                    "--project-name",
                    name,
                    "start",
                ],
            )
            .await
        } else {
            run_cmd("docker", &["start", &container_name(name)]).await
        }
    })
    .await
    .map_err(|_| AppsError::CommandFailed(format!("starting app '{name}' timed out")))?
}

/// Ensure Docker stores data on bcachefs by symlinking /var/lib/docker.
/// Must be called before Docker starts — Docker reads data-root at startup.
async fn configure_docker_data_root(filesystem: Option<&str>) -> Result<String, AppsError> {
    let fs_name = if let Some(name) = filesystem {
        name.to_string()
    } else {
        let fs_base = Path::new("/fs");
        let mut entries = tokio::fs::read_dir(fs_base)
            .await
            .map_err(|e| AppsError::CommandFailed(format!("cannot read /fs: {e}")))?;
        let mut found = None;
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false)
                && fs_root_is_mounted(&path.to_string_lossy())
            {
                found = Some(entry.file_name().to_string_lossy().into_owned());
                break;
            }
        }
        found.ok_or_else(|| AppsError::CommandFailed("no mounted filesystems under /fs".into()))?
    };

    let fs_root = format!("/fs/{fs_name}");
    if !fs_root_is_mounted(&fs_root) {
        return Err(AppsError::CommandFailed(format!(
            "filesystem '{fs_name}' is not mounted at {fs_root}"
        )));
    }

    // Ensure the apps subvolume exists first
    let apps_path = format!("/fs/{fs_name}/apps");
    if !Path::new(&apps_path).exists() {
        run_cmd("bcachefs", &["subvolume", "create", &apps_path])
            .await
            .map_err(|e| AppsError::CommandFailed(format!("create apps subvolume: {e}")))?;
        info!("Created apps subvolume at {apps_path}");
    }

    let docker_data = format!("{apps_path}/docker");
    tokio::fs::create_dir_all(&docker_data)
        .await
        .map_err(|e| AppsError::CommandFailed(format!("create {docker_data}: {e}")))?;

    let docker_lib = Path::new("/var/lib/docker");

    // If /var/lib/docker is already a symlink to the right place, nothing to do
    if let Ok(target) = tokio::fs::read_link(docker_lib).await
        && target.to_string_lossy() == docker_data
    {
        info!("Docker data symlink already points to {docker_data}");
        return Ok(apps_path);
    }

    // Stop Docker if running (we need to move/replace its data dir)
    let _ = run_cmd("systemctl", &["stop", DOCKER_SERVICE]).await;

    // Remove an empty default directory or a symlink, including the dangling
    // state left when the apps subvolume is deleted (#502). A populated real
    // directory or unexpected file may contain operator data and must block
    // enablement rather than be deleted.
    clear_path_for_symlink(docker_lib).await?;

    // Create symlink
    tokio::fs::symlink(&docker_data, docker_lib)
        .await
        .map_err(|e| {
            AppsError::CommandFailed(format!("symlink {docker_data} -> /var/lib/docker: {e}"))
        })?;

    info!("Symlinked /var/lib/docker -> {docker_data}");
    Ok(apps_path)
}

/// Remove an empty directory or symlink at `path` so a fresh symlink can be
/// created there. Refuse populated directories and non-directory files because
/// they may contain operator data. Uses `symlink_metadata` (lstat), so a
/// dangling symlink is correctly detected and removed (#502).
async fn clear_path_for_symlink(path: &Path) -> Result<(), AppsError> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if meta.file_type().is_symlink() => tokio::fs::remove_file(path)
            .await
            .map_err(|e| AppsError::CommandFailed(format!("remove symlink {path:?}: {e}"))),
        Ok(meta) if meta.is_dir() => tokio::fs::remove_dir(path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::DirectoryNotEmpty {
                AppsError::CommandFailed(format!(
                    "refusing to replace nonempty Docker data directory {}; move or migrate its contents first",
                    path.display()
                ))
            } else {
                AppsError::CommandFailed(format!("remove empty dir {path:?}: {e}"))
            }
        }),
        Ok(_) => Err(AppsError::CommandFailed(format!(
            "refusing to replace Docker data path {}; move it aside first",
            path.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(AppsError::CommandFailed(format!("stat {path:?}: {e}"))),
    }
}

/// Whether Docker's data-root is safe to start dockerd against.
///
/// v0.0.10 (`configure_docker_data_root`) replaced `/var/lib/docker`
/// with a symlink onto the apps bcachefs filesystem. When that
/// filesystem isn't mounted at boot — a failed mount, a still-locked
/// encrypted FS, a slow/absent device — the symlink dangles. dockerd's
/// startup `os.MkdirAll("/var/lib/docker")` then stat-fails the target
/// and falls through to `mkdir()` on the link inode itself, returning
/// `mkdir /var/lib/docker: file exists`; systemd retries, hits
/// `start-limit-hit`, and the apps UI wedges (#424).
///
/// The enable path guards this by running `configure_docker_data_root`
/// first; the boot `restore()` path historically did not. This check
/// closes that gap so `restore()` starts Docker only when the data-root
/// is a real directory or a symlink whose target resolves.
///
/// Returns `Err(target)` carrying the unresolved link target when the
/// data-root is a dangling symlink; `Ok(())` otherwise — a real dir, a
/// resolving symlink, or an absent path (dockerd then creates a plain
/// dir on the root FS itself, same as a fresh pre-v0.0.10 install).
fn docker_data_root_status(docker_lib: &Path) -> Result<(), String> {
    let Ok(link_meta) = std::fs::symlink_metadata(docker_lib) else {
        // Absent — dockerd creates it. Safe.
        return Ok(());
    };
    if !link_meta.file_type().is_symlink() {
        // Plain directory (pre-v0.0.10 layout, or non-bcachefs box). Safe.
        return Ok(());
    }
    // Symlink: only safe if the target resolves. `metadata` follows the
    // link, so an error here means the target is missing (dangling).
    if std::fs::metadata(docker_lib).is_ok() {
        return Ok(());
    }
    let target = std::fs::read_link(docker_lib)
        .map(|t| t.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "<unreadable>".to_string());
    Err(target)
}

// ── Container image inspection ──────────────────────────────

struct ImageMetadata {
    ports: Vec<AppPort>,
    volumes: Vec<AppVolume>,
    user: Option<String>,
    subpath_recipe: Option<SubPathRecipe>,
}

/// Look up a sub-path recipe for the given normalized image repo (e.g.
/// `grafana/grafana`, `vaultwarden/server`, `library/redis`). Matching
/// on the repo path rather than the full image ref means tagged
/// variants (`grafana/grafana:11.5`), the OCI registry prefix, and
/// the `:latest` shortcut all share the same recipe.
///
/// Keep this table small and audited: every entry is a vouched-for
/// recipe with values verified against the upstream's own docs. When
/// in doubt, *don't* add an entry — leaving an app to fall through to
/// `probe_proxy_compat` (which disables ingress with a clear reason)
/// is strictly safer than guessing env values that might
/// silently break the app behind the scenes.
fn match_subpath_recipe(repo: &str) -> Option<SubPathRecipe> {
    match repo {
        // Grafana: serves correctly behind a sub-path when both vars
        // are set. Using `%(protocol)s`/`%(domain)s` lets Grafana fill
        // in scheme + host from its own [server] section at render
        // time, so the recipe doesn't have to know the operator's
        // hostname. `serve_from_sub_path` is the toggle that actually
        // makes Grafana strip the prefix when matching internal routes.
        // Source: https://grafana.com/tutorials/run-grafana-behind-a-proxy/
        "grafana/grafana" | "grafana/grafana-oss" | "grafana/grafana-enterprise" => {
            Some(SubPathRecipe {
                display_name: "Grafana sub-path mode".to_string(),
                env: vec![
                    AppEnv {
                        name: "GF_SERVER_ROOT_URL".to_string(),
                        value: "%(protocol)s://%(domain)s/apps/{name}/".to_string(),
                        is_image_default: false,
                    },
                    AppEnv {
                        name: "GF_SERVER_SERVE_FROM_SUB_PATH".to_string(),
                        value: "true".to_string(),
                        is_image_default: false,
                    },
                ],
            })
        }
        // Vaultwarden: DOMAIN is the *full* URL (scheme + host + path,
        // no trailing slash). It's used for CSRF/origin checks and
        // WebAuthn rpId, so it has to match exactly what the browser
        // sees — that's why we template both scheme and host and let
        // the WebUI fill them in from window.location rather than
        // hard-coding http://. Source:
        // https://github.com/dani-garcia/vaultwarden/wiki/Proxy-examples
        "vaultwarden/server" => Some(SubPathRecipe {
            display_name: "Vaultwarden sub-path mode".to_string(),
            env: vec![AppEnv {
                name: "DOMAIN".to_string(),
                value: "{scheme}://{host}/apps/{name}".to_string(),
                is_image_default: false,
            }],
        }),
        _ => None,
    }
}

async fn inspect_image_metadata(image: &str) -> Result<ImageMetadata, String> {
    let parsed = parse_image_ref(image).map_err(|error| error.to_string())?;
    let registry = if parsed.registry == "docker.io" {
        "registry-1.docker.io".to_string()
    } else {
        parsed.registry
    };
    let repo = parsed.repository;
    let tag = parsed.reference;
    let client = reqwest::Client::new();

    let registry_url = if registry.starts_with("http") {
        registry.clone()
    } else {
        format!("https://{registry}")
    };

    // Fetch an anonymous bearer token for registries that require one even
    // for public images. We previously hard-coded the Docker Hub flow
    // (auth.docker.io / service=registry.docker.io), which meant any
    // ghcr.io / quay.io / etc. image silently 401'd — the unauth response
    // came back as an error JSON without `config.digest`, and the user
    // saw "no config digest in manifest" with no ports prefilled. This
    // generalises to any registry that publishes the standard Bearer
    // realm at `https://<registry>/token?…`, which is what Docker Hub,
    // ghcr.io, and quay.io all do.
    let token = fetch_registry_token(&client, &registry, &repo).await;

    // Fetch manifest. Accept both single-arch manifests and multi-arch
    // manifest lists / OCI indexes; for the latter we pick the linux/amd64
    // entry and re-fetch its manifest.
    let manifest_url = format!("{registry_url}/v2/{repo}/manifests/{tag}");
    let manifest = fetch_manifest_json(&client, &manifest_url, token.as_deref()).await?;
    let manifest = match manifest["manifests"].as_array() {
        Some(entries) => {
            // Multi-arch list: pick linux/amd64 (matches NASty's target).
            let chosen = entries
                .iter()
                .find(|m| {
                    m["platform"]["os"].as_str() == Some("linux")
                        && m["platform"]["architecture"].as_str() == Some("amd64")
                })
                .or_else(|| entries.first())
                .ok_or("manifest list is empty")?;
            let digest = chosen["digest"]
                .as_str()
                .ok_or("manifest list entry missing digest")?;
            let sub_url = format!("{registry_url}/v2/{repo}/manifests/{digest}");
            fetch_manifest_json(&client, &sub_url, token.as_deref()).await?
        }
        None => manifest,
    };

    let config_digest = manifest["config"]["digest"]
        .as_str()
        .ok_or("no config digest in manifest")?;

    // Fetch config blob
    let config_url = format!("{registry_url}/v2/{repo}/blobs/{config_digest}");
    let mut req = client.get(&config_url);
    if let Some(ref t) = token {
        req = req.bearer_auth(t);
    }
    let config: serde_json::Value = req
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;

    // ── ExposedPorts ──────────────────────────────────────────
    let exposed = config["config"]["ExposedPorts"]
        .as_object()
        .or_else(|| config["container_config"]["ExposedPorts"].as_object());

    let mut ports = Vec::new();
    if let Some(exposed_ports) = exposed {
        for (key, _) in exposed_ports {
            let parts: Vec<&str> = key.split('/').collect();
            if let Some(port_str) = parts.first()
                && let Ok(port) = port_str.parse::<u16>()
            {
                let protocol = parts
                    .get(1)
                    .map(|p| p.to_uppercase())
                    .unwrap_or_else(|| "TCP".to_string());
                let name = if ports.is_empty() {
                    "http".to_string()
                } else {
                    format!("port-{}", ports.len())
                };
                ports.push(AppPort {
                    name,
                    container_port: port,
                    host_port: None,
                    protocol,
                });
            }
        }
    }
    ports.sort_by_key(|p| p.container_port);

    // ── Volumes ───────────────────────────────────────────────
    // `VOLUME /var/lib/haze` in the Dockerfile lands here. The WebUI
    // prefills these as Volume rows so the user doesn't have to know which
    // paths the image needs to be persistent — which is the exact gap that
    // had haze crash-looping on an empty install (SQLite couldn't open
    // /var/lib/haze/haze.sqlite because the path lived on the writable layer
    // owned by root, not on a bind mount).
    let declared_volumes = config["config"]["Volumes"]
        .as_object()
        .or_else(|| config["container_config"]["Volumes"].as_object());
    let mut volumes = Vec::new();
    if let Some(vol_map) = declared_volumes {
        for (mount_path, _) in vol_map {
            // Synthesize a friendly name from the last path segment
            // (e.g. /var/lib/haze → "haze", /data → "data").
            let name = mount_path
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or("data")
                .to_string();
            volumes.push(AppVolume {
                name,
                mount_path: mount_path.clone(),
                host_path: String::new(),
            });
        }
    }
    volumes.sort_by(|a, b| a.mount_path.cmp(&b.mount_path));

    // ── User ──────────────────────────────────────────────────
    let user = config["config"]["User"]
        .as_str()
        .or_else(|| config["container_config"]["User"].as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty());

    // ── Sub-path recipe ──────────────────────────────────────
    // Look up by repo (e.g. `grafana/grafana`). The `library/` prefix
    // that parse_image_ref adds for bare Docker Hub images is stripped
    // back out here so a hypothetical `library/foo` recipe wouldn't be
    // necessary (it'd just be `foo` in the table).
    let lookup_repo = repo.strip_prefix("library/").unwrap_or(&repo);
    let subpath_recipe = match_subpath_recipe(lookup_repo);

    Ok(ImageMetadata {
        ports,
        volumes,
        user,
        subpath_recipe,
    })
}

/// Ask a registry for an anonymous pull token. Best-effort: returns
/// `None` if the registry isn't one we know how to talk to or the token
/// endpoint doesn't respond. The caller then makes the manifest request
/// without auth, which works for genuinely open registries and produces
/// a clearer 401 for ones that need auth we don't have.
///
/// Each registry hosts its own token endpoint at a different path; we
/// keep a small table rather than chasing `WWW-Authenticate` headers
/// from a 401 (which would be the technically correct approach but
/// doubles the round-trips for the common case).
async fn fetch_registry_token(
    client: &reqwest::Client,
    registry: &str,
    repo: &str,
) -> Option<String> {
    let token_url = match registry {
        "registry-1.docker.io" => format!(
            "https://auth.docker.io/token?service=registry.docker.io&scope=repository:{repo}:pull"
        ),
        "ghcr.io" => format!("https://ghcr.io/token?service=ghcr.io&scope=repository:{repo}:pull"),
        "quay.io" => {
            format!("https://quay.io/v2/auth?service=quay.io&scope=repository:{repo}:pull")
        }
        _ => return None,
    };
    let resp: serde_json::Value = client
        .get(&token_url)
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    // Both `token` and `access_token` are seen in the wild — ghcr returns
    // `token`, some Docker Hub flows have returned `access_token`. Try both.
    resp["token"]
        .as_str()
        .or_else(|| resp["access_token"].as_str())
        .map(String::from)
}

async fn fetch_manifest_json(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
) -> Result<serde_json::Value, String> {
    let mut req = client.get(url).header(
        "Accept",
        "application/vnd.oci.image.index.v1+json, \
         application/vnd.docker.distribution.manifest.list.v2+json, \
         application/vnd.oci.image.manifest.v1+json, \
         application/vnd.docker.distribution.manifest.v2+json",
    );
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    req.send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        AppVolume, ComposePullPolicy, InstallAppRequest, StartupConfig, canonical_registry_host,
        completes_ok_within, compose_file_args, compose_pull_due, docker_data_root_status,
        extract_user_env, parse_compose_duration, parse_compose_inventory, parse_image_ref,
        render_env_file, render_startup_override, validate_app_name, validate_new_app_name,
        validate_new_app_request, validate_simple_volumes, validate_volume_name,
    };
    use chrono::{DateTime, TimeDelta, Utc};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    #[tokio::test]
    async fn bounded_operation_distinguishes_success_error_and_stall() {
        assert!(completes_ok_within(Duration::ZERO, async { Ok::<_, ()>(()) }).await);
        assert!(!completes_ok_within(Duration::ZERO, async { Err::<(), _>(()) }).await);
        assert!(
            !completes_ok_within(Duration::ZERO, std::future::pending::<Result<(), ()>>(),).await
        );
    }

    #[test]
    fn new_app_name_accepts_conservative_grammar() {
        for name in ["a", "app-1", "app_1", &"x".repeat(63)] {
            assert!(validate_new_app_name(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn new_app_name_rejects_unsafe_or_noncanonical_names() {
        for name in [
            "",
            "App",
            "old.app",
            "-app",
            "_app",
            "../app",
            "app/name",
            "app\nname",
            "app name",
            "app!",
            &"x".repeat(64),
        ] {
            assert!(validate_new_app_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn existing_app_name_keeps_safe_legacy_names_manageable() {
        for name in ["old.app", "Legacy-App_1", &"x".repeat(250)] {
            assert!(validate_app_name(name).is_ok(), "{name}");
        }
        for name in [
            ".hidden",
            "../app",
            "app/name",
            "app\nname",
            &"x".repeat(251),
        ] {
            assert!(validate_app_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn generated_volume_name_must_be_one_component() {
        for name in ["config", "media files", ".cache"] {
            assert!(validate_volume_name(name).is_ok(), "{name}");
        }
        for name in ["", ".", "..", "../data", "data/cache", "line\nbreak"] {
            assert!(validate_volume_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn new_app_request_rejects_generated_volume_traversal() {
        let request = InstallAppRequest {
            name: "safe-app".to_string(),
            image: "example/image:latest".to_string(),
            ports: Vec::new(),
            env: Vec::new(),
            volumes: vec![AppVolume {
                name: "../escape".to_string(),
                mount_path: "/data".to_string(),
                host_path: String::new(),
            }],
            cpu_limit: None,
            memory_limit: None,
            allow_unsafe: false,
            subdomain: None,
            network: None,
            static_ip: None,
            registry_credential_ids: None,
        };

        assert!(validate_new_app_request(&request).is_err());
    }

    #[test]
    fn env_file_project_name_only_when_no_user_env() {
        assert_eq!(
            render_env_file("immich", None),
            "COMPOSE_PROJECT_NAME=immich\n"
        );
        // Whitespace-only user env is treated as none.
        assert_eq!(
            render_env_file("immich", Some("  \n \n")),
            "COMPOSE_PROJECT_NAME=immich\n"
        );
    }

    #[test]
    fn env_file_appends_user_env_after_marker() {
        let rendered = render_env_file("immich", Some("DB_PASSWORD=secret\nUPLOAD_LOCATION=/fs/x"));
        assert!(rendered.starts_with("COMPOSE_PROJECT_NAME=immich\n"));
        assert!(rendered.contains("DB_PASSWORD=secret\nUPLOAD_LOCATION=/fs/x\n"));
        // The project name comes before the user block.
        assert!(
            rendered.find("COMPOSE_PROJECT_NAME").unwrap() < rendered.find("DB_PASSWORD").unwrap()
        );
    }

    #[test]
    fn user_env_round_trips_and_hides_managed_header() {
        let user = "DB_PASSWORD=secret\n# a comment\nUPLOAD_LOCATION=/fs/x";
        let extracted = extract_user_env(&render_env_file("immich", Some(user)));
        assert_eq!(extracted.as_deref(), Some(user));
        // No user env → nothing to extract, and the managed line never leaks.
        assert_eq!(extract_user_env(&render_env_file("immich", None)), None);
        assert!(!render_env_file("immich", Some(user)).is_empty());
    }

    #[test]
    fn extract_user_env_none_for_legacy_env_without_marker() {
        // A .env written before this feature (project name only) has no marker.
        assert_eq!(extract_user_env("COMPOSE_PROJECT_NAME=old\n"), None);
    }

    #[test]
    fn startup_override_pins_each_service_to_no() {
        let out = render_startup_override(&["web".to_string(), "db".to_string()]);
        assert!(out.contains("services:\n"));
        assert!(out.contains("  \"web\":\n    restart: \"no\"\n"));
        assert!(out.contains("  \"db\":\n    restart: \"no\"\n"));
        // Empty stack → just the header, no service entries.
        let empty = render_startup_override(&[]);
        assert!(empty.contains("services:\n"));
        assert!(!empty.contains("restart:"));
    }

    #[test]
    fn compose_inventory_reports_declared_service_names() {
        let compose = r#"
services:
  web:
    image: example/web:latest
    pull_policy: always
  worker:
    build: .
    scale: 2
  db:
    image: postgres:18
    deploy:
      replicas: 2
  debug:
    image: example/debug:latest
    profiles: [debug]
  built-image:
    build: .
    image: example/built:latest
  local-only:
    image: example/local:latest
    pull_policy: never
"#;
        let (services, images, pull_policies) =
            parse_compose_inventory(compose, None).expect("valid compose inventory");

        assert_eq!(
            services,
            [
                "built-image",
                "db",
                "db",
                "local-only",
                "web",
                "worker",
                "worker"
            ]
        );
        assert_eq!(
            images,
            [
                "example/built:latest",
                "example/debug:latest",
                "example/local:latest",
                "example/web:latest",
                "postgres:18"
            ]
        );
        assert_eq!(
            pull_policies.get("example/web:latest"),
            Some(&ComposePullPolicy::Always)
        );
        assert_eq!(
            pull_policies.get("postgres:18"),
            Some(&ComposePullPolicy::Missing)
        );
        assert!(!pull_policies.contains_key("example/local:latest"));

        let active = std::collections::HashSet::from([
            "built-image".to_string(),
            "debug".to_string(),
            "local-only".to_string(),
            "web".to_string(),
        ]);
        let (active_services, active_images, _) =
            parse_compose_inventory(compose, Some(&active)).expect("effective inventory");
        assert_eq!(
            active_services,
            ["built-image", "debug", "local-only", "web"]
        );
        assert_eq!(
            active_images,
            [
                "example/built:latest",
                "example/debug:latest",
                "example/web:latest"
            ]
        );
    }

    #[test]
    fn compose_inventory_accepts_and_merges_periodic_pull_policies() {
        let compose = r#"
services:
  daily:
    image: example/daily:latest
    pull_policy: daily
  weekly:
    image: example/weekly:latest
    pull_policy: weekly
  slower:
    image: example/shared:latest
    pull_policy: every_2h
  faster:
    image: example/shared:latest
    pull_policy: every_30m
  force-periodic:
    image: example/forced:latest
    pull_policy: daily
  force-always:
    image: example/forced:latest
    pull_policy: always
  optional:
    image: example/optional:latest
    pull_policy: missing
  optional-skip:
    image: example/optional:latest
    pull_policy: never
  skip-only:
    image: example/local:latest
    pull_policy: build
"#;
        let (_, _, policies) =
            parse_compose_inventory(compose, None).expect("periodic policies are valid");

        assert_eq!(
            policies.get("example/daily:latest"),
            Some(&ComposePullPolicy::Refresh(TimeDelta::days(1)))
        );
        assert_eq!(
            policies.get("example/weekly:latest"),
            Some(&ComposePullPolicy::Refresh(TimeDelta::weeks(1)))
        );
        assert_eq!(
            policies.get("example/shared:latest"),
            Some(&ComposePullPolicy::Refresh(TimeDelta::minutes(30)))
        );
        assert_eq!(
            policies.get("example/forced:latest"),
            Some(&ComposePullPolicy::Always)
        );
        assert_eq!(
            policies.get("example/optional:latest"),
            Some(&ComposePullPolicy::Missing)
        );
        assert!(!policies.contains_key("example/local:latest"));
        assert!(
            parse_compose_inventory(
                "services:\n  web:\n    image: nginx\n    pull_policy: every_sometime\n",
                None
            )
            .is_none()
        );
    }

    #[test]
    fn compose_periodic_duration_matches_compose_grammar() {
        assert_eq!(
            parse_compose_duration("1w2d3h4m5.5s"),
            Some(
                TimeDelta::weeks(1)
                    + TimeDelta::days(2)
                    + TimeDelta::hours(3)
                    + TimeDelta::minutes(4)
                    + TimeDelta::seconds(5)
                    + TimeDelta::milliseconds(500)
            )
        );
        assert_eq!(
            parse_compose_duration("10s1us693ns"),
            Some(TimeDelta::seconds(10) + TimeDelta::microseconds(1) + TimeDelta::nanoseconds(693))
        );
        assert_eq!(parse_compose_duration("-1h"), Some(-TimeDelta::hours(1)));
        assert!(parse_compose_duration("12hours").is_none());
        assert!(parse_compose_duration("1h30").is_none());
    }

    #[test]
    fn periodic_pull_is_due_from_docker_last_tag_time() {
        let now = DateTime::parse_from_rfc3339("2026-09-16T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let daily = ComposePullPolicy::Refresh(TimeDelta::days(1));

        assert!(compose_pull_due(daily, false, None, now));
        assert!(compose_pull_due(daily, true, None, now));
        assert!(!compose_pull_due(
            daily,
            true,
            Some(now - TimeDelta::hours(23)),
            now
        ));
        assert!(!compose_pull_due(
            daily,
            true,
            Some(now - TimeDelta::days(1)),
            now
        ));
        assert!(compose_pull_due(
            daily,
            true,
            Some(now - TimeDelta::hours(25)),
            now
        ));
    }

    #[test]
    fn omitted_registry_bindings_are_distinct_from_an_explicit_clear() {
        let omitted: InstallAppRequest = serde_json::from_value(serde_json::json!({
            "name": "app",
            "image": "example/app:latest"
        }))
        .unwrap();
        assert_eq!(omitted.registry_credential_ids, None);

        let cleared: InstallAppRequest = serde_json::from_value(serde_json::json!({
            "name": "app",
            "image": "example/app:latest",
            "registry_credential_ids": []
        }))
        .unwrap();
        assert_eq!(cleared.registry_credential_ids, Some(Vec::new()));
    }

    #[test]
    fn compose_file_args_omits_override_when_absent() {
        // A name whose override file won't exist in the test environment
        // yields just the compose file (`-f <yml>`), no override.
        let args = compose_file_args("definitely-not-a-real-stack-xyz");
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "-f");
        assert!(args[1].ends_with("/definitely-not-a-real-stack-xyz/docker-compose.yml"));
    }

    #[test]
    fn managed_startup_sorts_by_order_then_name() {
        let mut stacks: Vec<(String, StartupConfig)> = vec![
            (
                "zeta".into(),
                StartupConfig {
                    managed: true,
                    order: 2,
                    delay_secs: 0,
                },
            ),
            (
                "alpha".into(),
                StartupConfig {
                    managed: true,
                    order: 1,
                    delay_secs: 0,
                },
            ),
            (
                "beta".into(),
                StartupConfig {
                    managed: true,
                    order: 1,
                    delay_secs: 0,
                },
            ),
        ];
        stacks.sort_by(|a, b| a.1.order.cmp(&b.1.order).then_with(|| a.0.cmp(&b.0)));
        let names: Vec<&str> = stacks.iter().map(|(n, _)| n.as_str()).collect();
        // order 1 (alpha, beta by name) before order 2 (zeta).
        assert_eq!(names, ["alpha", "beta", "zeta"]);
    }

    /// A process-unique scratch path under the temp dir. The crate has
    /// no tempfile dev-dep; this keeps tests self-contained.
    fn unique_tmp(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let p =
            std::env::temp_dir().join(format!("nasty-apps-test-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn network_list_order_is_stable() {
        use super::{ManagedNetwork, NetworkSummary, sort_network_summaries};
        let net = |name: &str, managed: bool, attached: &[&str]| NetworkSummary {
            spec: ManagedNetwork {
                name: name.into(),
                driver: "bridge".into(),
                parent: None,
                subnet: None,
                gateway: None,
                ip_range: None,
                vlan: None,
                host_shim: false,
                shim_ip: None,
            },
            exists: true,
            managed,
            attached_apps: attached.iter().map(|s| s.to_string()).collect(),
        };
        let mut a = vec![
            net("zeta", false, &[]),
            net("bridge", false, &["web", "db", "web"]),
            net("lan", true, &[]),
            net("iot", true, &["mqtt"]),
        ];
        let mut b: Vec<_> = a.iter().rev().cloned().collect();
        sort_network_summaries(&mut a);
        sort_network_summaries(&mut b);
        let names = |v: &[NetworkSummary]| -> Vec<String> {
            v.iter().map(|n| n.spec.name.clone()).collect()
        };
        assert_eq!(names(&a), ["iot", "lan", "bridge", "zeta"]);
        assert_eq!(names(&a), names(&b));
        assert_eq!(a[2].attached_apps, ["db", "web"]);
    }

    #[test]
    fn containers_are_grouped_by_compose_project_in_order() {
        use super::group_by_compose_project;
        use bollard::models::ContainerSummary;
        let c = |id: &str, project: Option<&str>| ContainerSummary {
            id: Some(id.into()),
            labels: project
                .map(|p| [("com.docker.compose.project".to_string(), p.to_string())].into()),
            ..Default::default()
        };
        let grouped = group_by_compose_project(vec![
            c("a1", Some("alpha")),
            c("b1", Some("beta")),
            c("x", None),
            c("a2", Some("alpha")),
        ]);
        let ids =
            |p: &str| -> Vec<String> { grouped[p].iter().map(|c| c.id.clone().unwrap()).collect() };
        assert_eq!(grouped.len(), 2);
        assert_eq!(ids("alpha"), ["a1", "a2"]);
        assert_eq!(ids("beta"), ["b1"]);
    }

    #[tokio::test]
    async fn compose_inventory_cache_follows_the_stack_files() {
        use super::{
            CachedInventory, INVENTORY_CACHE, cached_compose_inventory, stack_fingerprint,
        };
        let dir = unique_tmp("inventory-cache");
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let compose = dir.join("docker-compose.yml");
        std::fs::write(&compose, "services: {web: {image: nginx}}\n").unwrap();
        std::fs::write(dir.join(".env"), "TAG=1\n").unwrap();

        let before = stack_fingerprint(&dir).await.unwrap();
        // Only regular files directly in the stack directory count.
        assert_eq!(before.len(), 2);
        assert_eq!(stack_fingerprint(&dir).await.unwrap(), before);
        std::fs::write(dir.join(".env"), "TAG=22\n").unwrap();
        assert_ne!(stack_fingerprint(&dir).await.unwrap(), before);

        // A fresh entry with the current fingerprint is served without
        // running `docker compose config`.
        let cached = (
            vec!["web".to_string()],
            vec!["nginx".to_string()],
            Default::default(),
        );
        let fingerprint = stack_fingerprint(&dir).await.unwrap();
        INVENTORY_CACHE.lock().unwrap().insert(
            compose.clone(),
            CachedInventory {
                fingerprint,
                computed_at: std::time::Instant::now(),
                inventory: cached.clone(),
            },
        );
        let (names, images, _) = cached_compose_inventory(&compose).await.unwrap();
        assert_eq!((names, images), (cached.0, cached.1));
        INVENTORY_CACHE.lock().unwrap().remove(&compose);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn apps_config_removal_reports_failures_and_tolerates_absence() {
        let base = unique_tmp("config-removal");
        std::fs::create_dir_all(&base).unwrap();
        let config = base.join("apps-enabled");
        std::fs::write(&config, b"{}").unwrap();

        super::AppsService::remove_config(&config).await.unwrap();
        assert!(!config.exists());
        super::AppsService::remove_config(&config).await.unwrap();

        std::fs::create_dir(&config).unwrap();
        assert!(super::AppsService::remove_config(&config).await.is_err());
        assert!(config.is_dir());

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn data_root_absent_is_ok() {
        // Fresh box: no /var/lib/docker yet — dockerd creates it.
        let missing = unique_tmp("absent").join("docker");
        assert!(docker_data_root_status(&missing).is_ok());
    }

    // ── clear_path_for_symlink (#502) ──────────────────────────────

    #[tokio::test]
    async fn clear_path_removes_dangling_symlink() {
        // The #502 case: apps subvolume deleted out from under the
        // data-root leaves /var/lib/docker as a symlink to a now-missing
        // target. Path::exists() reports it absent (follows the link),
        // but it must still be removed so the re-create symlink doesn't
        // hit EEXIST.
        let base = unique_tmp("dangling");
        std::fs::create_dir_all(&base).unwrap();
        let link = base.join("docker");
        std::os::unix::fs::symlink(base.join("gone-target"), &link).unwrap();
        assert!(
            !link.exists(),
            "precondition: dangling symlink reads as absent"
        );
        assert!(
            link.symlink_metadata().is_ok(),
            "but the link itself is present"
        );
        super::clear_path_for_symlink(&link).await.unwrap();
        assert!(
            link.symlink_metadata().is_err(),
            "dangling symlink should be gone"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn clear_path_removes_empty_dir_symlink_and_noops_absent() {
        let base = unique_tmp("clear-variants");
        std::fs::create_dir_all(&base).unwrap();

        // Empty real directory → removed.
        let dir = base.join("realdir");
        std::fs::create_dir(&dir).unwrap();
        super::clear_path_for_symlink(&dir).await.unwrap();
        assert!(!dir.exists());

        // Live symlink → removed (target left intact).
        let target = base.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let link = base.join("live-link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        super::clear_path_for_symlink(&link).await.unwrap();
        assert!(link.symlink_metadata().is_err(), "symlink removed");
        assert!(target.exists(), "target preserved");

        // Absent path → no-op Ok.
        super::clear_path_for_symlink(&base.join("nope"))
            .await
            .unwrap();

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn clear_path_preserves_populated_directory() {
        let dir = unique_tmp("populated-data-root");
        let data = dir.join("volumes/important-data");
        std::fs::create_dir_all(data.parent().unwrap()).unwrap();
        std::fs::write(&data, b"keep me").unwrap();

        let err = super::clear_path_for_symlink(&dir)
            .await
            .expect_err("populated Docker data must block replacement");

        assert!(err.to_string().contains("refusing to replace nonempty"));
        assert_eq!(std::fs::read(&data).unwrap(), b"keep me");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn clear_path_preserves_regular_file() {
        let file = unique_tmp("file-data-root");
        std::fs::write(&file, b"keep me").unwrap();

        let err = super::clear_path_for_symlink(&file)
            .await
            .expect_err("unexpected Docker data file must block replacement");

        assert!(
            err.to_string()
                .contains("refusing to replace Docker data path")
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"keep me");
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn data_root_plain_dir_is_ok() {
        // Pre-v0.0.10 / non-bcachefs layout: a real directory.
        let dir = unique_tmp("plaindir");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(docker_data_root_status(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_root_resolving_symlink_is_ok() {
        // v0.0.10 happy path: symlink → an existing dir on a mounted FS.
        let base = unique_tmp("goodlink");
        std::fs::create_dir_all(&base).unwrap();
        let target = base.join("apps-docker");
        std::fs::create_dir_all(&target).unwrap();
        let link = base.join("docker");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(docker_data_root_status(&link).is_ok());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn data_root_dangling_symlink_is_err() {
        // #424: FS not mounted/unlocked → symlink target absent. This is
        // the case that must NOT start Docker.
        let base = unique_tmp("danglink");
        std::fs::create_dir_all(&base).unwrap();
        let target = base.join("not-mounted/apps-docker");
        let link = base.join("docker");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = docker_data_root_status(&link).expect_err("dangling link must be rejected");
        assert!(err.contains("not-mounted/apps-docker"), "got: {err}");
        let _ = std::fs::remove_dir_all(&base);
    }

    fn vol(host_path: &str) -> AppVolume {
        AppVolume {
            name: "v".to_string(),
            mount_path: "/data".to_string(),
            host_path: host_path.to_string(),
        }
    }

    #[tokio::test]
    async fn appdata_symlink_creates_flips_and_is_idempotent() {
        let base = unique_tmp("appdata-link");
        std::fs::create_dir_all(&base).unwrap();
        let t1 = base.join("a");
        let t2 = base.join("b");
        std::fs::create_dir_all(&t1).unwrap();
        std::fs::create_dir_all(&t2).unwrap();
        let link = base.join("appdata");
        super::ensure_appdata_symlink(t1.to_str().unwrap(), &link)
            .await
            .unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), t1);
        // Idempotent on the same target…
        super::ensure_appdata_symlink(t1.to_str().unwrap(), &link)
            .await
            .unwrap();
        // …and flips to a new one (the relocation switch).
        super::ensure_appdata_symlink(t2.to_str().unwrap(), &link)
            .await
            .unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), t2);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn appdata_symlink_refuses_to_replace_real_dir() {
        // A real directory at the link path could be user data —
        // never delete it.
        let base = unique_tmp("appdata-realdir");
        let link = base.join("appdata");
        std::fs::create_dir_all(&link).unwrap();
        let target = base.join("t");
        std::fs::create_dir_all(&target).unwrap();
        super::ensure_appdata_symlink(target.to_str().unwrap(), &link)
            .await
            .unwrap_err();
        assert!(link.is_dir(), "real dir must survive");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn empty_host_path_is_fine() {
        // Auto-generated path under storage base; install creates it.
        validate_simple_volumes("myapp", "/var/lib/nasty/apps-data", &[vol("")], false).unwrap();
    }

    #[test]
    fn strict_allows_app_data_dir_and_fs() {
        validate_simple_volumes(
            "myapp",
            "/var/lib/nasty/apps-data",
            &[vol("/var/lib/nasty/apps-data/myapp/cfg"), vol("/fs/photos")],
            false,
        )
        .unwrap();
    }

    #[test]
    fn strict_allows_appdata() {
        // The stable /appdata symlink (#436) is sandbox territory.
        validate_simple_volumes(
            "myapp",
            "/var/lib/nasty/apps-data",
            &[vol("/appdata/myapp/config")],
            false,
        )
        .unwrap();
    }

    #[test]
    fn strict_rejects_appdata_prefix_lookalike() {
        // "/appdata-evil" must not ride on the "/appdata" allowance.
        validate_simple_volumes(
            "myapp",
            "/var/lib/nasty/apps-data",
            &[vol("/appdata-evil/x")],
            false,
        )
        .unwrap_err();
    }

    #[test]
    fn strict_rejects_outside_allowlist() {
        let e = validate_simple_volumes(
            "myapp",
            "/var/lib/nasty/apps-data",
            &[vol("/home/user/data")],
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("/home/user/data"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn strict_rejects_symlink_that_escapes_the_app_data_dir() {
        use std::os::unix::fs::symlink;

        let base = unique_tmp("simple-bind-symlink");
        let storage = base.join("storage");
        let app_dir = storage.join("myapp");
        let outside = base.join("outside");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let link = app_dir.join("escape");
        symlink(&outside, &link).unwrap();

        validate_simple_volumes(
            "myapp",
            storage.to_str().unwrap(),
            &[vol(link.to_str().unwrap())],
            false,
        )
        .unwrap_err();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn strict_rejects_etc() {
        validate_simple_volumes("myapp", "/var/lib/nasty/apps-data", &[vol("/etc")], false)
            .unwrap_err();
    }

    #[test]
    fn unsafe_allows_arbitrary_paths() {
        validate_simple_volumes(
            "myapp",
            "/var/lib/nasty/apps-data",
            &[vol("/etc"), vol("/home/user/data"), vol("/dev/shm")],
            true,
        )
        .unwrap();
    }

    #[test]
    fn unsafe_still_rejects_root() {
        let e = validate_simple_volumes("myapp", "/var/lib/nasty/apps-data", &[vol("/")], true)
            .unwrap_err()
            .to_string();
        assert!(e.contains("'/'"), "{e}");
    }

    #[test]
    fn unsafe_still_rejects_dotdot() {
        let e = validate_simple_volumes(
            "myapp",
            "/var/lib/nasty/apps-data",
            &[vol("/var/lib/nasty/apps-data/myapp/../auth.json")],
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains(".."), "{e}");
    }

    #[test]
    fn unsafe_still_rejects_engine_state() {
        let e = validate_simple_volumes(
            "myapp",
            "/var/lib/nasty/apps-data",
            &[vol("/var/lib/nasty/auth.json")],
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("engine state"), "{e}");
    }

    #[test]
    fn unsafe_still_allows_app_data_under_engine_state() {
        // app-data dir is /var/lib/nasty/apps-data/<name> and is the deliberate exception.
        validate_simple_volumes(
            "myapp",
            "/var/lib/nasty/apps-data",
            &[vol("/var/lib/nasty/apps-data/myapp/foo")],
            true,
        )
        .unwrap();
    }

    use super::{
        AppsService, CheckComposeRequest, CheckDevicesRequest, CheckVolumesRequest, chown_args,
        existing_chown_target, extract_compose_binds, extract_line_number,
        parse_compose_diagnostics, validate_chown_target,
    };

    #[tokio::test]
    async fn check_devices_reports_missing_with_parent_existing() {
        // /dev exists on every Linux host; the named device cannot.
        let svc = AppsService::new();
        let r = svc
            .check_devices(CheckDevicesRequest {
                paths: vec!["/dev/this-device-cannot-exist-nasty-test".to_string()],
            })
            .await;
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].path, "/dev/this-device-cannot-exist-nasty-test");
        assert!(r[0].parent_exists, "/dev should exist");
    }

    #[tokio::test]
    async fn check_devices_flags_missing_parent() {
        let svc = AppsService::new();
        let r = svc
            .check_devices(CheckDevicesRequest {
                paths: vec!["/this-parent-cannot-exist-nasty-test/whatever".to_string()],
            })
            .await;
        assert_eq!(r.len(), 1);
        assert!(!r[0].parent_exists);
    }

    #[tokio::test]
    async fn check_devices_skips_existing() {
        // /dev/null is on every Linux host. Don't report it.
        let svc = AppsService::new();
        let r = svc
            .check_devices(CheckDevicesRequest {
                paths: vec!["/dev/null".to_string()],
            })
            .await;
        assert!(r.is_empty(), "expected empty, got {r:?}");
    }

    #[tokio::test]
    async fn check_devices_skips_blank_entries() {
        let svc = AppsService::new();
        let r = svc
            .check_devices(CheckDevicesRequest {
                paths: vec!["".to_string(), "   ".to_string()],
            })
            .await;
        assert!(r.is_empty());
    }

    // ── Compose bind parser ──

    #[test]
    fn extract_binds_short_form_with_user() {
        let yaml = r#"
services:
  jellyfin:
    image: jellyfin/jellyfin
    user: "3001:100"
    volumes:
      - /home/jellyfin:/config
      - /home/jellyfin/cache:/cache
"#;
        let binds = extract_compose_binds(yaml);
        assert_eq!(binds.len(), 2);
        assert_eq!(binds[0].service, "jellyfin");
        assert_eq!(binds[0].host_path, "/home/jellyfin");
        assert_eq!(binds[0].mount_path, "/config");
        assert_eq!(binds[0].expected_uid, Some(3001));
        assert_eq!(binds[0].expected_gid, Some(100));
        assert_eq!(binds[1].host_path, "/home/jellyfin/cache");
    }

    #[test]
    fn extract_binds_long_form() {
        let yaml = r#"
services:
  app:
    image: foo
    user: "1000"
    volumes:
      - type: bind
        source: /fs/tank/media
        target: /media
"#;
        let binds = extract_compose_binds(yaml);
        assert_eq!(binds.len(), 1);
        assert_eq!(binds[0].host_path, "/fs/tank/media");
        assert_eq!(binds[0].mount_path, "/media");
        assert_eq!(binds[0].expected_uid, Some(1000));
        assert_eq!(binds[0].expected_gid, None);
    }

    #[test]
    fn extract_binds_skips_named_volume() {
        let yaml = r#"
services:
  db:
    image: postgres
    user: "1000:1000"
    volumes:
      - data:/var/lib/postgresql/data
volumes:
  data:
"#;
        let binds = extract_compose_binds(yaml);
        assert!(binds.is_empty(), "got {binds:?}");
    }

    #[test]
    fn extract_binds_falls_back_to_puid_pgid_list_form() {
        let yaml = r#"
services:
  jellyfin:
    image: lscr.io/linuxserver/jellyfin
    environment:
      - PUID=1000
      - PGID=1000
    volumes:
      - /home/jelly:/config
"#;
        let binds = extract_compose_binds(yaml);
        assert_eq!(binds.len(), 1);
        assert_eq!(binds[0].expected_uid, Some(1000));
        assert_eq!(binds[0].expected_gid, Some(1000));
    }

    #[test]
    fn extract_binds_falls_back_to_puid_pgid_map_form() {
        let yaml = r#"
services:
  jellyfin:
    image: lscr.io/linuxserver/jellyfin
    environment:
      PUID: 1000
      PGID: 1000
    volumes:
      - /home/jelly:/config
"#;
        let binds = extract_compose_binds(yaml);
        assert_eq!(binds.len(), 1);
        assert_eq!(binds[0].expected_uid, Some(1000));
        assert_eq!(binds[0].expected_gid, Some(1000));
    }

    #[test]
    fn extract_binds_skips_username_user_field() {
        // We don't resolve names server-side; treat as "no expected user".
        let yaml = r#"
services:
  app:
    image: foo
    user: "alice"
    volumes:
      - /home/alice:/data
"#;
        let binds = extract_compose_binds(yaml);
        assert_eq!(binds.len(), 1);
        assert_eq!(binds[0].expected_uid, None);
    }

    #[test]
    fn validate_chown_target_rejects_dangerous_paths() {
        for bad in [
            "/",
            "//",
            "/./",
            "/fs",
            "/fs/",
            "/etc/../passwd",
            "/var/lib/nasty",
            "/var//lib/nasty",
            "/var/lib/nasty/auth.json",
            "relative/path",
        ] {
            assert!(
                validate_chown_target(bad).is_err(),
                "expected rejection for {bad}"
            );
        }
    }

    #[test]
    fn validate_chown_target_accepts_paths_outside_fs() {
        // Paths outside `/fs/` get past the FS-mounted check
        // unconditionally — the user opted into allow_unsafe territory
        // and we don't manage those mounts.
        for ok in ["/home/jellyfin", "/var/lib/foo"] {
            assert!(
                validate_chown_target(ok).is_ok(),
                "expected accept for {ok}"
            );
        }
    }

    #[test]
    fn existing_chown_target_requires_a_real_non_symlink_path() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("data");
        std::fs::create_dir(&target).unwrap();
        assert_eq!(
            existing_chown_target(target.to_str().unwrap()).unwrap(),
            std::fs::canonicalize(&target).unwrap()
        );

        let link = temp.path().join("link");
        symlink(&target, &link).unwrap();
        assert!(existing_chown_target(link.to_str().unwrap()).is_err());
        assert!(existing_chown_target(temp.path().join("missing").to_str().unwrap()).is_err());
    }

    #[test]
    fn chown_arguments_do_not_dereference_or_cross_symlinks() {
        assert_eq!(
            chown_args("1000:1000", Path::new("/appdata/example"), false),
            ["-h", "--", "1000:1000", "/appdata/example"]
        );
        assert_eq!(
            chown_args("1000:1000", Path::new("/appdata/example"), true),
            [
                "-h",
                "-R",
                "-P",
                "--preserve-root",
                "--",
                "1000:1000",
                "/appdata/example",
            ]
        );
    }

    #[test]
    fn fs_root_segment_extracts_first_path_segment() {
        assert_eq!(super::fs_root_segment("/fs/tank/media"), Some("tank"));
        assert_eq!(super::fs_root_segment("/fs/first"), Some("first"));
        assert_eq!(
            super::fs_root_segment("/fs/pool/subvol/nested/path"),
            Some("pool"),
        );
    }

    #[test]
    fn fs_root_segment_returns_none_outside_fs() {
        assert_eq!(super::fs_root_segment("/home/user"), None);
        assert_eq!(super::fs_root_segment("/etc"), None);
        assert_eq!(super::fs_root_segment("relative/path"), None);
    }

    #[test]
    fn fs_root_segment_returns_none_for_bare_fs() {
        // `/fs/` with nothing after isn't a valid bind source — we
        // never pre-create the root of /fs.
        assert_eq!(super::fs_root_segment("/fs/"), None);
        assert_eq!(super::fs_root_segment("/fs"), None);
    }

    #[test]
    fn validate_fs_root_mounted_passes_paths_outside_fs() {
        // Paths outside /fs aren't our concern — they're allow_unsafe
        // host paths, the user owns them.
        assert!(super::validate_fs_root_mounted("/home/jellyfin").is_ok());
        assert!(super::validate_fs_root_mounted("/var/lib/foo").is_ok());
    }

    #[test]
    fn validate_fs_root_mounted_rejects_unmounted_fs() {
        // No /fs/this-filesystem-does-not-exist-nasty-test on any
        // CI runner. The error message must name the missing fs so
        // the WebUI can show a clear hint.
        let e =
            super::validate_fs_root_mounted("/fs/this-filesystem-does-not-exist-nasty-test/media")
                .unwrap_err()
                .to_string();
        assert!(
            e.contains("this-filesystem-does-not-exist-nasty-test"),
            "error should name the missing fs: {e}",
        );
    }

    // ── compose lint (#439) ────────────────────────────────────

    #[test]
    fn parse_compose_diagnostics_extracts_yaml_line() {
        let d = parse_compose_diagnostics("yaml: line 9: did not find expected key\n", "/tmp/x");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].line, Some(9));
        assert!(d[0].message.contains("did not find expected key"));
    }

    #[test]
    fn parse_compose_diagnostics_strips_temp_path() {
        let stderr = "validating /tmp/.tmpAb12/docker-compose.yml: services.web Additional property foo is not allowed\n";
        let d = parse_compose_diagnostics(stderr, "/tmp/.tmpAb12/docker-compose.yml");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].line, None);
        assert!(
            d[0].message.starts_with("validating docker-compose.yml:"),
            "temp path should be replaced: {}",
            d[0].message
        );
    }

    #[test]
    fn parse_compose_diagnostics_drops_warning_noise() {
        let stderr = "WARN[0000] the attribute `version` is obsolete\n\
                      time=\"x\" level=warning msg=\"foo\"\n\
                      yaml: line 3: mapping values are not allowed in this context\n";
        let d = parse_compose_diagnostics(stderr, "/tmp/x");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].line, Some(3));
    }

    #[test]
    fn parse_compose_diagnostics_handles_unmarshal_block() {
        let stderr = "yaml: unmarshal errors:\n  line 4: cannot unmarshal !!str `80` into int\n";
        let d = parse_compose_diagnostics(stderr, "/tmp/x");
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].line, None);
        assert_eq!(d[1].line, Some(4));
    }

    #[test]
    fn extract_line_number_ignores_non_numeric() {
        assert_eq!(extract_line_number("a line of text"), None);
        assert_eq!(extract_line_number("no reference at all"), None);
    }

    /// Broken indentation is caught by the in-process YAML stage with a
    /// line number — no docker spawn involved, so this is CI-safe.
    #[tokio::test]
    async fn check_compose_flags_yaml_syntax_with_line() {
        let svc = AppsService::new();
        let r = svc
            .check_compose(CheckComposeRequest {
                compose: "services:\n  app:\n   image: foo\n  bad indent: [\n".to_string(),
            })
            .await;
        assert!(!r.valid);
        assert!(!r.schema_checked);
        assert_eq!(r.diagnostics.len(), 1);
        assert!(r.diagnostics[0].line.is_some(), "got {:?}", r.diagnostics);
        assert!(r.diagnostics[0].message.starts_with("YAML syntax:"));
    }

    #[tokio::test]
    async fn check_compose_empty_input_is_quietly_valid() {
        let svc = AppsService::new();
        let r = svc
            .check_compose(CheckComposeRequest {
                compose: "   \n".to_string(),
            })
            .await;
        assert!(r.valid);
        assert!(r.diagnostics.is_empty());
    }

    #[tokio::test]
    async fn check_volumes_returns_nothing_when_no_user_set() {
        // Without a `user:` field and no PUID/PGID, the container runs
        // as root and there's nothing to flag.
        let svc = AppsService::new();
        let r = svc
            .check_volumes(CheckVolumesRequest {
                compose: r#"
services:
  app:
    image: foo
    volumes:
      - /tmp:/data
"#
                .to_string(),
            })
            .await;
        assert!(r.is_empty(), "got {r:?}");
    }

    #[tokio::test]
    async fn check_volumes_flags_missing_source_dir() {
        // /tmp is outside /fs so the FS-mounted check passes and the
        // path falls into the normal "doesn't exist yet — will be
        // pre-created" branch.
        let svc = AppsService::new();
        let r = svc
            .check_volumes(CheckVolumesRequest {
                compose: r#"
services:
  app:
    image: foo
    user: "3001:100"
    volumes:
      - /tmp/this-source-does-not-exist-nasty-test:/data
"#
                .to_string(),
            })
            .await;
        assert_eq!(r.len(), 1);
        assert!(!r[0].exists);
        assert!(!r[0].filesystem_missing);
        assert_eq!(r[0].expected_uid, 3001);
    }

    #[tokio::test]
    async fn check_volumes_does_not_offer_repairs_for_symlinks() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        let link = temp.path().join("link");
        std::fs::create_dir(&target).unwrap();
        symlink(&target, &link).unwrap();

        let svc = AppsService::new();
        for host_path in [link.display().to_string(), format!("{}/.", link.display())] {
            let mismatches = svc
                .check_volumes(CheckVolumesRequest {
                    compose: format!(
                        "services:\n  app:\n    image: foo\n    user: \"4294967294:4294967294\"\n    volumes:\n      - {host_path}:/data\n"
                    ),
                })
                .await;
            assert!(mismatches.is_empty(), "got {mismatches:?}");
        }
    }

    #[tokio::test]
    async fn check_volumes_flags_filesystem_missing_for_unmounted_fs() {
        // `/fs/<X>/…` where `<X>` is not mounted: the original bug
        // would have led to `mkdir -p /fs/<X>/...` on rootfs during
        // pre-create. We surface this as a distinct mismatch with
        // filesystem_missing=true so the WebUI shows a "fix your
        // source path" warning instead of a friendly create hint.
        let svc = AppsService::new();
        let r = svc
            .check_volumes(CheckVolumesRequest {
                compose: r#"
services:
  app:
    image: foo
    user: "3001:100"
    volumes:
      - /fs/this-filesystem-does-not-exist-nasty-test/media:/media
"#
                .to_string(),
            })
            .await;
        assert_eq!(r.len(), 1);
        assert!(r[0].filesystem_missing);
        assert!(!r[0].exists);
    }

    // ── parse_ss_listener_line ──

    use super::{SsListener, parse_ss_listener_line};

    #[test]
    fn parse_ss_ipv4_with_process() {
        let l = parse_ss_listener_line(
            r#"LISTEN 0      4096   0.0.0.0:443 0.0.0.0:* users:(("nginx",pid=1753,fd=6))"#,
        )
        .expect("should parse");
        assert_eq!(
            l,
            SsListener {
                port: 443,
                process: "nginx".to_string()
            }
        );
    }

    #[test]
    fn parse_ss_ipv6_dual_bind() {
        // `[::]:443` is the IPv6-any form ss emits when a TCP socket is
        // bound on `::` and there's no explicit IPv4-only socket.
        let l = parse_ss_listener_line(
            r#"LISTEN 0      4096   [::]:80 [::]:* users:(("caddy",pid=42,fd=3))"#,
        )
        .expect("should parse");
        assert_eq!(l.port, 80);
        assert_eq!(l.process, "caddy");
    }

    #[test]
    fn parse_ss_wildcard_address() {
        let l = parse_ss_listener_line(r#"LISTEN 0 128 *:22 *:* users:(("sshd",pid=900,fd=4))"#)
            .expect("should parse");
        assert_eq!(l.port, 22);
        assert_eq!(l.process, "sshd");
    }

    #[test]
    fn parse_ss_without_users_column() {
        // Without `-p` or without privilege, `ss` omits the trailing
        // users column entirely. We still want the port; process
        // falls back to "unknown".
        let l = parse_ss_listener_line(r#"LISTEN 0 4096 127.0.0.1:9100 0.0.0.0:*"#)
            .expect("should parse");
        assert_eq!(l.port, 9100);
        assert_eq!(l.process, "unknown");
    }

    #[test]
    fn parse_ss_header_returns_none() {
        // The first row of `ss -tlnp` output is the column header. Our
        // caller `.skip(1)`s past it, but the parser should also bail
        // because "Local" isn't a parseable port.
        let h = parse_ss_listener_line(
            "State Recv-Q Send-Q Local Address:Port Peer Address:Port Process",
        );
        assert!(h.is_none(), "header should not parse: {h:?}");
    }

    #[test]
    fn parse_ss_blank_line_returns_none() {
        assert!(parse_ss_listener_line("").is_none());
        assert!(parse_ss_listener_line("   ").is_none());
    }

    #[test]
    fn parse_ss_garbage_returns_none() {
        assert!(parse_ss_listener_line("not ss output").is_none());
    }

    // ── parse_image_user ──

    use super::parse_image_user;

    #[test]
    fn parse_image_user_empty_is_none() {
        assert_eq!(parse_image_user(""), None);
        assert_eq!(parse_image_user("   "), None);
    }

    #[test]
    fn parse_image_user_root_is_none() {
        // Both spellings — chowning to root is always a no-op so we
        // shouldn't bother walking the dir.
        assert_eq!(parse_image_user("root"), None);
        assert_eq!(parse_image_user("0"), None);
        assert_eq!(parse_image_user("0:0"), None);
    }

    #[test]
    fn parse_image_user_numeric_uid_only() {
        // No group → gid defaults to uid (matches docker's behaviour
        // when only User is set in a Dockerfile).
        assert_eq!(parse_image_user("1000"), Some((1000, 1000)));
    }

    #[test]
    fn parse_image_user_numeric_uid_gid() {
        assert_eq!(parse_image_user("1000:2000"), Some((1000, 2000)));
        assert_eq!(parse_image_user("65532:65532"), Some((65532, 65532)));
    }

    #[test]
    fn parse_image_user_named_nonroot() {
        // Well-known distroless convention — the specific case that
        // brought us here via haze. Both bare and uid:gid spellings
        // resolve to 65532.
        assert_eq!(parse_image_user("nonroot"), Some((65532, 65532)));
        assert_eq!(parse_image_user("nonroot:nonroot"), Some((65532, 65532)));
    }

    #[test]
    fn parse_image_user_named_mixed_uid_gid() {
        // Mix-and-match: numeric uid + named group, or vice versa.
        assert_eq!(parse_image_user("65532:nonroot"), Some((65532, 65532)));
        assert_eq!(parse_image_user("nonroot:65532"), Some((65532, 65532)));
    }

    #[test]
    fn parse_image_user_unknown_named_is_none() {
        // No well-known table entry → we refuse to guess, returning
        // None so install() leaves the dir root-owned and warns.
        assert_eq!(parse_image_user("plex"), None);
        assert_eq!(parse_image_user("ubuntu"), None);
    }

    // ── find_absolute_asset_path ──

    use super::find_absolute_asset_path;

    #[test]
    fn absolute_asset_found_in_link_href() {
        // The exact failure mode from haze: <link href="/favicon.svg"> in
        // HTML served at /apps/haze/. We should pick up `/favicon.svg`
        // because it's an absolute path outside the prefix.
        let html = r#"<link rel="icon" href="/favicon.svg"><script src="/assets/a.js"></script>"#;
        assert_eq!(
            find_absolute_asset_path(html, "/apps/haze/"),
            Some("/favicon.svg".to_string())
        );
    }

    #[test]
    fn relative_paths_are_ok() {
        // Apps that emit relative or prefix-scoped asset paths can serve
        // happily behind /apps/<name>/, so we shouldn't flag them.
        let html = r#"<link href="./style.css"><script src="assets/a.js"></script>"#;
        assert_eq!(find_absolute_asset_path(html, "/apps/haze/"), None);
    }

    #[test]
    fn paths_already_under_prefix_are_ok() {
        // If the upstream is smart enough to honour a base-path config and
        // already emits paths under our prefix, the proxy works as-is.
        let html =
            r#"<link href="/apps/grafana/public/style.css"><script src="/apps/grafana/main.js">"#;
        assert_eq!(find_absolute_asset_path(html, "/apps/grafana/"), None);
    }

    #[test]
    fn protocol_relative_urls_are_ok() {
        // `//cdn.example.com/foo` is an external URL the browser fetches
        // straight from the CDN — not routed through our proxy, so it
        // can't fail the way the haze case does.
        let html = r#"<script src="//cdn.example.com/lib.js"></script>"#;
        assert_eq!(find_absolute_asset_path(html, "/apps/x/"), None);
    }

    #[test]
    fn query_and_fragment_are_stripped_for_comparison() {
        // `/main.js?v=1#x` is the same file as `/main.js`, so the prefix
        // check has to operate on the path part.
        let html = r#"<script src="/main.js?v=1#x"></script>"#;
        assert_eq!(
            find_absolute_asset_path(html, "/apps/foo/"),
            Some("/main.js".to_string())
        );
    }

    #[test]
    fn single_quoted_attributes_work() {
        // HTML allows both quote styles; the scanner has to track which
        // quote opened the value to close on the same one.
        let html = "<script src='/main.js'></script>";
        assert_eq!(
            find_absolute_asset_path(html, "/apps/foo/"),
            Some("/main.js".to_string())
        );
    }

    // ── match_subpath_recipe ──

    use super::match_subpath_recipe;

    #[test]
    fn subpath_recipe_grafana_all_variants() {
        // grafana, grafana-oss, grafana-enterprise are the three image
        // names Grafana ships; all need the same env to serve under a
        // sub-path.
        for repo in [
            "grafana/grafana",
            "grafana/grafana-oss",
            "grafana/grafana-enterprise",
        ] {
            let r = match_subpath_recipe(repo).unwrap_or_else(|| panic!("no recipe for {repo}"));
            assert_eq!(r.display_name, "Grafana sub-path mode");
            let keys: Vec<_> = r.env.iter().map(|e| e.name.as_str()).collect();
            assert!(
                keys.contains(&"GF_SERVER_ROOT_URL"),
                "missing GF_SERVER_ROOT_URL for {repo}"
            );
            assert!(
                keys.contains(&"GF_SERVER_SERVE_FROM_SUB_PATH"),
                "missing GF_SERVER_SERVE_FROM_SUB_PATH for {repo}"
            );
            let root = r
                .env
                .iter()
                .find(|e| e.name == "GF_SERVER_ROOT_URL")
                .unwrap();
            // Must contain the {name} placeholder so the WebUI can
            // substitute the app name (otherwise a Grafana installed as
            // "grafana-prod" would still emit /apps/grafana/ URLs).
            assert!(
                root.value.contains("{name}"),
                "GF_SERVER_ROOT_URL missing {{name}} placeholder"
            );
        }
    }

    #[test]
    fn subpath_recipe_vaultwarden() {
        let r = match_subpath_recipe("vaultwarden/server").expect("vaultwarden recipe missing");
        assert_eq!(r.display_name, "Vaultwarden sub-path mode");
        assert_eq!(r.env.len(), 1);
        assert_eq!(r.env[0].name, "DOMAIN");
        // Both {scheme} and {host} placeholders are required so the
        // WebUI can render the exact origin the browser sees (Vaultwarden
        // CSRF-checks against DOMAIN).
        assert!(r.env[0].value.contains("{scheme}"));
        assert!(r.env[0].value.contains("{host}"));
        assert!(r.env[0].value.contains("{name}"));
        // Trailing slash must NOT be present — Vaultwarden docs are
        // explicit on this, and a trailing slash breaks the CSRF check.
        assert!(!r.env[0].value.ends_with('/'));
    }

    #[test]
    fn subpath_recipe_unknown_returns_none() {
        // Unknown apps fall through to the post-install proxy probe
        // (probe_proxy_compat) — never silently guess.
        assert_eq!(
            match_subpath_recipe("library/redis").map(|r| r.display_name),
            None
        );
        assert_eq!(
            match_subpath_recipe("ghcr.io/consi/haze").map(|r| r.display_name),
            None
        );
        assert_eq!(match_subpath_recipe("").map(|r| r.display_name), None);
    }

    // ── validate_subdomain ──

    use super::validate_subdomain;

    #[test]
    fn validate_subdomain_accepts_normal_fqdns() {
        // The common-case operator input — anything with a dot and
        // hyphens-not-at-edges should pass. Caddy will pick up the
        // hostname from the match block and obtain a cert via the
        // operator's existing ACME config.
        assert!(validate_subdomain("jellyfin.example.com").is_ok());
        assert!(validate_subdomain("vault.nasty.local").is_ok());
        assert!(validate_subdomain("grafana-prod.lab.example.com").is_ok());
        assert!(validate_subdomain("a.b").is_ok());
    }

    #[test]
    fn validate_subdomain_rejects_single_label() {
        // No dot → likely a user typo. Caddy would technically serve
        // it but the cert story collapses (no TLD = no ACME), so we
        // reject and surface a clear message.
        let err = validate_subdomain("jellyfin").unwrap_err();
        assert!(err.contains("fully-qualified"), "msg was: {err}");
    }

    #[test]
    fn validate_subdomain_rejects_empty_and_garbage() {
        assert!(validate_subdomain("").is_err());
        assert!(validate_subdomain("a..b").is_err()); // empty label
        assert!(validate_subdomain("foo.example.com.").is_err()); // trailing-dot empty label
        assert!(validate_subdomain("-foo.example.com").is_err()); // leading hyphen
        assert!(validate_subdomain("foo-.example.com").is_err()); // trailing hyphen
        assert!(validate_subdomain("foo bar.example.com").is_err()); // space
        assert!(validate_subdomain("foo_bar.example.com").is_err()); // underscore
        assert!(validate_subdomain("foo.example.com:8080").is_err()); // port suffix
        assert!(validate_subdomain("http://foo.example.com").is_err()); // scheme
    }

    #[test]
    fn validate_subdomain_rejects_too_long() {
        // 64-char label
        let too_long_label = format!("{}.example.com", "a".repeat(64));
        assert!(validate_subdomain(&too_long_label).is_err());
        // 254-char total
        let too_long_total = format!("{}.example.com", "a".repeat(254 - ".example.com".len()));
        assert!(validate_subdomain(&too_long_total).is_err());
    }

    // ── splice_manifest_base ──

    use super::splice_manifest_base;

    #[test]
    fn splice_manifest_preserves_engine_keys() {
        // A reinstall must keep the subdomain + startup config that other
        // code paths own — the old full-overwrite dropped them.
        let existing = serde_json::json!({
            "name": "z",
            "image": "old:tag",
            "kind": "simple",
            "allow_unsafe": false,
            "ingress_subdomain": "z.0f.ee",
            "startup_managed": true,
            "startup_order": 3,
            "startup_delay_secs": 5
        });
        let out = splice_manifest_base(existing, "z", "new:tag", true, &["credential".into()]);
        assert_eq!(out["image"], "new:tag");
        assert_eq!(out["allow_unsafe"], true);
        assert_eq!(out["ingress_subdomain"], "z.0f.ee");
        assert_eq!(out["startup_managed"], true);
        assert_eq!(out["startup_order"], 3);
        assert_eq!(out["startup_delay_secs"], 5);
        assert_eq!(out["registry_credential_ids"][0], "credential");
    }

    #[test]
    fn splice_manifest_resets_proxy_disabled_reason() {
        // The post-install probe re-derives this; a now-fixed app must not
        // keep a stale "direct-port only" hint across a reinstall.
        let existing = serde_json::json!({
            "proxy_disabled_reason": "emits absolute asset paths"
        });
        let out = splice_manifest_base(existing, "haze", "img:tag", false, &[]);
        assert!(out.get("proxy_disabled_reason").is_none());
    }

    #[test]
    fn splice_manifest_handles_missing_or_corrupt() {
        // Empty (fresh install) and non-object (corrupt) both yield a clean
        // object with just the base fields.
        let fresh = splice_manifest_base(serde_json::json!({}), "a", "i", false, &[]);
        assert_eq!(fresh["name"], "a");
        assert_eq!(fresh["kind"], "simple");
        let corrupt = splice_manifest_base(serde_json::json!("not an object"), "a", "i", true, &[]);
        assert_eq!(corrupt["image"], "i");
        assert_eq!(corrupt["allow_unsafe"], true);
    }

    #[test]
    fn image_refs_canonicalize_registry_tags_ports_and_digests() {
        let docker = parse_image_ref("ubuntu").unwrap();
        assert_eq!(docker.registry, "docker.io");
        assert_eq!(docker.repository, "library/ubuntu");
        assert_eq!(docker.reference, "latest");

        let alias = parse_image_ref("registry-1.docker.io/team/app:1.2").unwrap();
        assert_eq!(alias.registry, "docker.io");
        assert_eq!(alias.repository, "team/app");
        assert_eq!(alias.reference, "1.2");

        let local = parse_image_ref("localhost:5000/team/app@sha256:abcd").unwrap();
        assert_eq!(local.registry, "localhost:5000");
        assert_eq!(local.repository, "team/app");
        assert_eq!(local.reference, "sha256:abcd");
        assert_eq!(local.from_image, "localhost:5000/team/app");

        let tagged_digest = parse_image_ref("ghcr.io/team/app:stable@sha256:abcd").unwrap();
        assert_eq!(tagged_digest.repository, "team/app");
        assert_eq!(tagged_digest.from_image, "ghcr.io/team/app");
        assert_eq!(tagged_digest.reference, "sha256:abcd");
    }

    #[test]
    fn registry_hosts_reject_schemes_paths_and_userinfo() {
        for invalid in [
            "https://ghcr.io",
            "ghcr.io/team",
            "user@ghcr.io",
            "ghcr.io?x=y",
        ] {
            assert!(
                canonical_registry_host(invalid).is_err(),
                "accepted {invalid}"
            );
        }
        assert_eq!(canonical_registry_host("DOCKER.IO.").unwrap(), "docker.io");
        assert_eq!(
            canonical_registry_host("registry-1.docker.io").unwrap(),
            "docker.io"
        );
        assert_eq!(
            canonical_registry_host("[2001:db8::1]:5000").unwrap(),
            "[2001:db8::1]:5000"
        );
    }

    #[test]
    fn registry_api_view_never_serializes_secret_material() {
        let stored: super::StoredRegistryCredential = serde_json::from_value(serde_json::json!({
            "id": "9f6e250d-bb20-4a87-81a8-6480f94e91ca",
            "label": "GHCR",
            "registry": "ghcr.io",
            "username": "octocat",
            "secret_encrypted": "ciphertext-marker"
        }))
        .unwrap();
        let json = serde_json::to_string(&stored.redacted()).unwrap();
        assert!(json.contains("\"has_secret\":true"));
        assert!(!json.contains("ciphertext-marker"));
        assert!(!json.contains("secret_encrypted"));
    }

    // ── resolve_ingress_subdomain ──

    use super::resolve_ingress_subdomain;

    #[test]
    fn resolve_subdomain_explicit_request_wins() {
        // Operator typed a subdomain → use it, regardless of what existed.
        assert_eq!(
            resolve_ingress_subdomain(Some("z.0f.ee"), Some("old.example.com".into())),
            Some("z.0f.ee".to_string())
        );
    }

    #[test]
    fn resolve_subdomain_absent_request_preserves_existing() {
        // The Edit→Save bug: form sends no subdomain, but one is already
        // assigned — preserve it instead of dropping the ingress.
        assert_eq!(
            resolve_ingress_subdomain(None, Some("z.0f.ee".into())),
            Some("z.0f.ee".to_string())
        );
        // Empty/whitespace request is treated as "not provided".
        assert_eq!(
            resolve_ingress_subdomain(Some("   "), Some("z.0f.ee".into())),
            Some("z.0f.ee".to_string())
        );
    }

    #[test]
    fn resolve_subdomain_fresh_install_is_path_prefix() {
        // No request, no existing manifest → path-prefix mode (None).
        assert_eq!(resolve_ingress_subdomain(None, None), None);
        assert_eq!(resolve_ingress_subdomain(Some(""), None), None);
    }

    // ── resolve_ingress_port ──

    use super::{
        AppRoute, MappedPort, missing_app_routes, parse_ingress_preferences,
        reconcile_ingress_port, resolve_ingress_port, sort_and_dedup_ports,
    };

    fn port(host: u16, proto: &str) -> MappedPort {
        MappedPort {
            host_port: host,
            container_port: host,
            protocol: proto.to_string(),
        }
    }

    #[test]
    fn ingress_port_pinned_choice_wins() {
        // The z-app bug: published 2300-2305 + 8080, pinned to 8080.
        let ports = vec![port(2300, "tcp"), port(2301, "tcp"), port(8080, "tcp")];
        assert_eq!(resolve_ingress_port(None, Some(8080), &ports), Some(8080));
    }

    #[test]
    fn ingress_port_unpinned_falls_back_to_first_tcp() {
        // No pin → lowest TCP (the historical default).
        let ports = vec![port(2300, "tcp"), port(8080, "tcp")];
        assert_eq!(resolve_ingress_port(None, None, &ports), Some(2300));
        // A UDP-first list still skips to the first TCP port.
        let mixed = vec![port(2300, "udp"), port(8080, "tcp")];
        assert_eq!(resolve_ingress_port(None, None, &mixed), Some(8080));
    }

    #[test]
    fn ingress_port_stale_pin_degrades_to_first_tcp() {
        // Pinned port no longer published (operator changed ports) → don't
        // dial a dead port; fall back to the first TCP port.
        let ports = vec![port(2300, "tcp"), port(8080, "tcp")];
        assert_eq!(resolve_ingress_port(None, Some(9999), &ports), Some(2300));
    }

    #[test]
    fn ingress_port_requested_choice_wins_then_falls_back_to_pin() {
        let ports = vec![port(8080, "tcp"), port(9090, "tcp")];
        assert_eq!(
            resolve_ingress_port(Some(9090), Some(8080), &ports),
            Some(9090)
        );
        assert_eq!(
            resolve_ingress_port(Some(9999), Some(8080), &ports),
            Some(8080)
        );
    }

    #[test]
    fn ingress_port_never_selects_udp_only_candidate() {
        let ports = vec![port(8080, "udp"), port(9090, "tcp")];
        assert_eq!(
            resolve_ingress_port(Some(8080), Some(8080), &ports),
            Some(9090)
        );
        assert_eq!(
            resolve_ingress_port(Some(8080), Some(8080), &[port(8080, "udp")]),
            None
        );
    }

    #[test]
    fn reconcile_keeps_a_pinned_port_while_the_container_is_down() {
        // #1135: a stopped/restarting container publishes no ports at boot.
        assert_eq!(reconcile_ingress_port(Some(8255), &[]), Some(8255));
        // Nothing pinned and nothing published: still no route.
        assert_eq!(reconcile_ingress_port(None, &[]), None);
    }

    #[test]
    fn reconcile_follows_live_ports_when_the_container_is_up() {
        let ports = vec![port(2300, "tcp"), port(8080, "tcp")];
        assert_eq!(reconcile_ingress_port(Some(8080), &ports), Some(8080));
        // A stale pin on a running container still degrades to the first TCP port.
        assert_eq!(reconcile_ingress_port(Some(9999), &ports), Some(2300));
        // Up, but publishing only UDP: the pin is not served, so no route.
        assert_eq!(
            reconcile_ingress_port(Some(8080), &[port(8080, "udp")]),
            None
        );
    }

    #[test]
    fn follow_up_adds_only_routes_caddy_lacks() {
        let route = |name: &str, host_port: u16| AppRoute {
            name: name.to_string(),
            host_port,
            subdomain: None,
        };
        let desired = vec![route("a", 1), route("b", 2), route("c", 3)];
        // "b" is in Caddy on another port: the follow-up leaves it alone,
        // and "z" (not desired) is never touched either.
        let existing = vec![route("b", 9), route("z", 4)];
        let missing: Vec<&str> = missing_app_routes(&desired, &existing)
            .into_iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(missing, vec!["a", "c"]);
        assert!(missing_app_routes(&desired, &desired).is_empty());
    }

    #[test]
    fn persisted_ingress_preferences_preserve_domain_and_port() {
        let manifest = serde_json::json!({
            "ingress_subdomain": " app.example.com ",
            "ingress_host_port": 8080,
        });
        assert_eq!(
            parse_ingress_preferences(&manifest).unwrap(),
            (Some("app.example.com".into()), Some(8080))
        );
        assert!(
            parse_ingress_preferences(&serde_json::json!({
                "ingress_subdomain": ["invalid"],
            }))
            .is_err()
        );
    }

    #[test]
    fn mapped_ports_preserve_tcp_and_udp_on_the_same_host_port() {
        let mut ports = vec![port(53, "udp"), port(53, "tcp"), port(53, "udp")];
        sort_and_dedup_ports(&mut ports);
        assert_eq!(ports.len(), 2);
        assert_eq!(
            (ports[0].host_port, ports[0].protocol.as_str()),
            (53, "tcp")
        );
        assert_eq!(
            (ports[1].host_port, ports[1].protocol.as_str()),
            (53, "udp")
        );
    }
}

#[cfg(test)]
mod network_tests {
    use super::*;

    fn ifaces() -> Vec<IfaceInfo> {
        vec![
            IfaceInfo {
                name: "eth0".into(),
                kind: "physical".into(),
                bridge_member: true,
            },
            IfaceInfo {
                name: "br0".into(),
                kind: "bridge".into(),
                bridge_member: false,
            },
            IfaceInfo {
                name: "eth1".into(),
                kind: "physical".into(),
                bridge_member: false,
            },
        ]
    }
    fn net(name: &str, driver: &str) -> ManagedNetwork {
        ManagedNetwork {
            name: name.into(),
            driver: driver.into(),
            parent: None,
            subnet: None,
            gateway: None,
            ip_range: None,
            vlan: None,
            host_shim: false,
            shim_ip: None,
        }
    }
    fn macvlan_on(parent: &str) -> ManagedNetwork {
        let mut n = net("x", "macvlan");
        n.parent = Some(parent.into());
        n
    }

    #[test]
    fn bridge_driver_rejects_parent() {
        let mut n = net("x", "bridge");
        n.parent = Some("br0".into());
        assert!(validate_network_spec(&n, &ifaces()).is_err());
    }
    #[test]
    fn macvlan_requires_parent() {
        assert!(validate_network_spec(&net("x", "macvlan"), &ifaces()).is_err());
    }
    #[test]
    fn unknown_parent_rejected() {
        assert!(validate_network_spec(&macvlan_on("eth9"), &ifaces()).is_err());
    }
    #[test]
    fn bridge_member_parent_rejected() {
        // eth0 is enslaved to a bridge — must use the bridge instead.
        assert!(validate_network_spec(&macvlan_on("eth0"), &ifaces()).is_err());
    }
    #[test]
    fn macvlan_on_bridge_ok() {
        let mut n = macvlan_on("br0");
        n.subnet = Some("192.168.1.0/24".into());
        n.gateway = Some("192.168.1.1".into());
        assert!(validate_network_spec(&n, &ifaces()).is_ok());
    }
    #[test]
    fn macvlan_on_standalone_nic_ok() {
        assert!(validate_network_spec(&macvlan_on("eth1"), &ifaces()).is_ok());
    }
    #[test]
    fn gateway_outside_subnet_rejected() {
        let mut n = macvlan_on("br0");
        n.subnet = Some("192.168.1.0/24".into());
        n.gateway = Some("10.0.0.1".into());
        assert!(validate_network_spec(&n, &ifaces()).is_err());
    }
    #[test]
    fn ip_range_outside_subnet_rejected() {
        let mut n = macvlan_on("br0");
        n.subnet = Some("192.168.1.0/24".into());
        n.ip_range = Some("10.0.0.0/28".into());
        assert!(validate_network_spec(&n, &ifaces()).is_err());
    }
    #[test]
    fn vlan_range_enforced() {
        let mut n = macvlan_on("br0");
        n.vlan = Some(5000);
        assert!(validate_network_spec(&n, &ifaces()).is_err());
    }
    #[test]
    fn bad_subnet_rejected() {
        let mut n = macvlan_on("br0");
        n.subnet = Some("not-a-cidr".into());
        assert!(validate_network_spec(&n, &ifaces()).is_err());
    }
    fn macvlan_shim(parent: &str) -> ManagedNetwork {
        let mut n = macvlan_on(parent);
        n.subnet = Some("192.168.1.0/24".into());
        n.host_shim = true;
        n.shim_ip = Some("192.168.1.2/24".into());
        n
    }

    #[test]
    fn host_shim_accepted_with_valid_shim_ip() {
        assert!(validate_network_spec(&macvlan_shim("br0"), &ifaces()).is_ok());
    }

    #[test]
    fn host_shim_rejected_without_shim_ip() {
        let mut n = macvlan_shim("br0");
        n.shim_ip = None;
        assert!(validate_network_spec(&n, &ifaces()).is_err());
    }

    #[test]
    fn host_shim_rejected_shim_ip_outside_subnet() {
        let mut n = macvlan_shim("br0");
        n.shim_ip = Some("10.9.9.9/24".into());
        assert!(validate_network_spec(&n, &ifaces()).is_err());
    }

    #[test]
    fn host_shim_rejected_without_subnet() {
        let mut n = macvlan_shim("br0");
        n.subnet = None;
        assert!(validate_network_spec(&n, &ifaces()).is_err());
    }

    #[test]
    fn host_shim_rejected_on_bridge_driver() {
        // bridge driver can't carry a host shim (and forbids a parent anyway).
        let mut n = net("x", "bridge");
        n.host_shim = true;
        n.subnet = Some("192.168.1.0/24".into());
        n.shim_ip = Some("192.168.1.2/24".into());
        assert!(validate_network_spec(&n, &ifaces()).is_err());
    }

    #[test]
    fn cidr_contains_ip_v4() {
        assert_eq!(
            cidr_contains_ip("192.168.1.0/24", "192.168.1.50"),
            Some(true)
        );
        assert_eq!(
            cidr_contains_ip("192.168.1.0/24", "192.168.2.50"),
            Some(false)
        );
        assert_eq!(cidr_contains_ip("10.0.0.0/8", "10.255.1.2"), Some(true));
        assert_eq!(cidr_contains_ip("192.168.1.0/24", "nope"), None);
    }
    #[test]
    fn cidr_contains_net_v4() {
        assert_eq!(
            cidr_contains_net("192.168.1.0/24", "192.168.1.64/27"),
            Some(true)
        );
        // less-specific inner can't be contained
        assert_eq!(
            cidr_contains_net("192.168.1.0/24", "192.168.0.0/23"),
            Some(false)
        );
        assert_eq!(
            cidr_contains_net("192.168.1.0/24", "10.0.0.0/28"),
            Some(false)
        );
    }
    #[test]
    fn cidr_family_mismatch_is_false() {
        assert_eq!(cidr_contains_ip("192.168.1.0/24", "fd00::1"), Some(false));
        assert_eq!(cidr_contains_ip("fd00::/64", "fd00::1"), Some(true));
    }

    #[test]
    fn ingress_incompatible_only_lan_ip_with_ports() {
        assert!(ingress_incompatible("macvlan", true).is_some());
        assert!(ingress_incompatible("ipvlan", true).is_some());
        assert!(ingress_incompatible("macvlan", false).is_none());
        assert!(ingress_incompatible("bridge", true).is_none());
    }

    #[test]
    fn reconcile_recreates_missing_skips_vanished_parent() {
        let persisted = vec![macvlan_named("present"), macvlan_named("missing"), {
            let mut n = macvlan_named("orphan");
            n.parent = Some("gone0".into());
            n
        }];
        let docker_names = vec!["present".to_string()];
        let iface_names = vec!["br0".to_string(), "eth1".to_string()];
        let plan = reconcile_plan(&persisted, &docker_names, &iface_names);
        assert_eq!(plan.to_create, vec!["missing".to_string()]);
        assert_eq!(plan.skipped_missing_parent, vec!["orphan".to_string()]);
    }
    fn macvlan_named(name: &str) -> ManagedNetwork {
        let mut n = net(name, "macvlan");
        n.parent = Some("br0".into());
        n
    }

    #[test]
    fn serde_omits_unset_optionals_and_roundtrips() {
        let n = net("x", "bridge");
        let j = serde_json::to_string(&n).unwrap();
        assert!(!j.contains("\"parent\""));
        assert!(!j.contains("\"subnet\""));
        assert_eq!(serde_json::from_str::<ManagedNetwork>(&j).unwrap(), n);
        // Minimal/legacy JSON loads with defaults.
        let min: ManagedNetwork =
            serde_json::from_str(r#"{"name":"y","driver":"macvlan","parent":"br0"}"#).unwrap();
        assert!(!min.host_shim);
        assert!(min.subnet.is_none());
    }
}
