//! NetworkManager D-Bus client.
//!
//! Talks to NM via zbus.  Read side: `list_connections`,
//! `get_settings`, `compute_diff`.  Write side: `AddConnection`,
//! `Connection.Update`, `Connection.Delete`, all wrapped by
//! `apply_profiles` which also activates the resulting profiles.
//! This is the active backend — `apply_config` in
//! `super::super::network` calls `apply_profiles` directly.

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::Serialize;
use zbus::Connection as DbusConnection;
use zbus::proxy;
use zbus::{OwnedObjectPath, OwnedVariant};

use super::{NmConnection, NmConnectionType, to_settings_dict};

/// NM's settings dict shape: `a{sa{sv}}` — section name → setting
/// name → variant. We use `OwnedVariant` so the dict can hold any
/// type NM expects (strings, integers, arrays of arrays of bytes,
/// etc.). The `to_settings_dict` converter in `super` produces this.
pub type SettingsDict = HashMap<String, HashMap<String, OwnedVariant>>;

// ── Proxies ────────────────────────────────────────────────────

#[proxy(
    interface = "org.freedesktop.NetworkManager.Settings",
    default_service = "org.freedesktop.NetworkManager",
    default_path = "/org/freedesktop/NetworkManager/Settings"
)]
trait Settings {
    /// Returns a list of object paths, one per persisted connection.
    fn list_connections(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
    /// Persist a new connection profile. NM writes the keyfile to
    /// `/etc/NetworkManager/system-connections/` and returns the
    /// object path of the new `Connection`. Does not activate.
    fn add_connection(&self, connection: SettingsDict) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(
    interface = "org.freedesktop.NetworkManager.Settings.Connection",
    default_service = "org.freedesktop.NetworkManager"
)]
trait ConnectionSettings {
    /// Read the connection's settings dict.  Used to identify
    /// NASty-managed connections (id starting with `nasty-`) and to
    /// diff against the desired profile set.
    fn get_settings(&self) -> zbus::Result<SettingsDict>;
    /// Replace the connection's settings dict in place. Profile
    /// identity (UUID, object path) is preserved. Does not re-activate;
    /// running connections need an explicit `nmcli connection up` to
    /// reload the new settings.
    fn update(&self, settings: SettingsDict) -> zbus::Result<()>;
    /// Remove the connection from NM. Deletes the on-disk keyfile.
    /// If the connection was active, NM deactivates it first.
    fn delete(&self) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.freedesktop.NetworkManager",
    default_service = "org.freedesktop.NetworkManager",
    default_path = "/org/freedesktop/NetworkManager"
)]
trait NetworkManager {
    fn get_devices(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
    /// Reload NM configuration in place. `flags = 0x1` (CONF) rereads
    /// `NetworkManager.conf` and its conf.d drop-ins — how our
    /// `unmanaged-devices` changes take effect without restarting NM
    /// (a restart would bounce every managed connection).
    fn reload(&self, flags: u32) -> zbus::Result<()>;
    /// Activate a connection on a device. Pass `/` for `specific_object`
    /// to let NM pick (the right call for our case — we don't bind to
    /// a specific access point or VPN secret). Returns the object path
    /// of the new ActiveConnection.
    fn activate_connection(
        &self,
        connection: &zbus::ObjectPath<'_>,
        device: &zbus::ObjectPath<'_>,
        specific_object: &zbus::ObjectPath<'_>,
    ) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(
    interface = "org.freedesktop.NetworkManager.Device",
    default_service = "org.freedesktop.NetworkManager"
)]
trait Device {
    /// Kernel interface name (`eth0`, `br0`, `bond0`, ...).  Used to
    /// resolve a profile's `interface_name` to the device path that
    /// `ActivateConnection` needs.
    #[zbus(property)]
    fn interface(&self) -> zbus::Result<String>;

    fn get_applied_connection(&self, flags: u32) -> zbus::Result<(SettingsDict, u64)>;
    fn reapply(&self, connection: SettingsDict, version_id: u64, flags: u32) -> zbus::Result<()>;
}

// ── Client ─────────────────────────────────────────────────────

/// NM DBus client. Holds a system-bus connection and the top-level
/// proxies. Cheap to construct — proxies don't open new connections.
pub struct NmDbusClient {
    conn: DbusConnection,
}

impl NmDbusClient {
    /// Connect to the system bus.  Fails if NM isn't running, the bus
    /// isn't reachable, or the user lacks access.  Surface the error
    /// verbatim — the `nm_preview` RPC reports it to the caller so a
    /// misconfigured box is immediately diagnosable.
    pub async fn new() -> Result<Self, String> {
        let conn = DbusConnection::system()
            .await
            .map_err(|e| format!("connect to system DBus: {e}"))?;
        Ok(Self { conn })
    }

    /// Ask NM to re-read NetworkManager.conf + conf.d drop-ins
    /// (Reload flag CONF = 0x1). Used after (re)writing the
    /// InfiniBand `unmanaged-devices` drop-in so ownership changes
    /// apply without restarting NM.
    pub async fn reload_conf(&self) -> Result<(), String> {
        let proxy = NetworkManagerProxy::new(&self.conn)
            .await
            .map_err(|e| format!("NM proxy: {e}"))?;
        proxy
            .reload(0x1)
            .await
            .map_err(|e| format!("NM Reload(CONF): {e}"))
    }

    /// Object paths for every persisted connection NM knows about.
    /// Includes external (Docker, libvirt, etc.) connections plus our
    /// `nasty-*` ones; the caller filters.
    pub async fn list_connections(&self) -> Result<Vec<OwnedObjectPath>, String> {
        let proxy = SettingsProxy::new(&self.conn)
            .await
            .map_err(|e| format!("settings proxy: {e}"))?;
        proxy
            .list_connections()
            .await
            .map_err(|e| format!("list_connections: {e}"))
    }

    /// Read a single connection's settings dict.
    pub async fn get_settings(&self, path: &OwnedObjectPath) -> Result<SettingsDict, String> {
        let proxy = ConnectionSettingsProxy::builder(&self.conn)
            .path(path.clone())
            .build()
            .await
            .map_err(|e| format!("connection proxy {path}: {e}"))?;
        proxy
            .get_settings()
            .await
            .map_err(|e| format!("get_settings {path}: {e}"))
    }

    /// All NASty-managed connections.  Discriminator: the
    /// `[connection].id` field starts with `nasty-`.  Returns
    /// (object path, settings) so callers can both compare settings
    /// and identify which path to update/delete.
    pub async fn list_nasty_connections(&self) -> Result<Vec<NmExisting>, String> {
        let mut out = Vec::new();
        for path in self.list_connections().await? {
            let settings = match self.get_settings(&path).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("skip unreadable connection {path}: {e}");
                    continue;
                }
            };
            let Some(id) = read_string(&settings, "connection", "id") else {
                continue;
            };
            if id.starts_with("nasty-") {
                out.push(NmExisting { path, id, settings });
            }
        }
        Ok(out)
    }

    /// Persist a new NASty-managed connection. Returns the object path
    /// of the new `Connection` for follow-up calls (Update, Delete).
    /// Does not activate.
    pub async fn add_connection(&self, settings: SettingsDict) -> Result<OwnedObjectPath, String> {
        let proxy = SettingsProxy::new(&self.conn)
            .await
            .map_err(|e| format!("settings proxy: {e}"))?;
        proxy
            .add_connection(settings)
            .await
            .map_err(|e| format!("add_connection: {e}"))
    }

    /// Replace an existing connection's settings dict in place.
    pub async fn update_connection(
        &self,
        path: &OwnedObjectPath,
        settings: SettingsDict,
    ) -> Result<(), String> {
        let proxy = ConnectionSettingsProxy::builder(&self.conn)
            .path(path.clone())
            .build()
            .await
            .map_err(|e| format!("connection proxy {path}: {e}"))?;
        proxy
            .update(settings)
            .await
            .map_err(|e| format!("update {path}: {e}"))
    }

    /// Delete a connection. NM removes the on-disk keyfile and (if
    /// active) deactivates it.
    pub async fn delete_connection(&self, path: &OwnedObjectPath) -> Result<(), String> {
        let proxy = ConnectionSettingsProxy::builder(&self.conn)
            .path(path.clone())
            .build()
            .await
            .map_err(|e| format!("connection proxy {path}: {e}"))?;
        proxy
            .delete()
            .await
            .map_err(|e| format!("delete {path}: {e}"))
    }

    /// Find the NM Device object path matching a kernel interface name
    /// (`eth0`, `br0`, `bond0`, ...). Returns `None` if no NM-managed
    /// device with that name exists — typical for an iface that's
    /// excluded by `unmanaged-devices`.
    pub async fn find_device_by_name(
        &self,
        iface: &str,
    ) -> Result<Option<OwnedObjectPath>, String> {
        let nm = NetworkManagerProxy::new(&self.conn)
            .await
            .map_err(|e| format!("nm proxy: {e}"))?;
        let devices = nm
            .get_devices()
            .await
            .map_err(|e| format!("get_devices: {e}"))?;
        for path in devices {
            let dev = DeviceProxy::builder(&self.conn)
                .path(path.clone())
                .build()
                .await
                .map_err(|e| format!("device proxy {path}: {e}"))?;
            match dev.interface().await {
                Ok(name) if name == iface => return Ok(Some(path)),
                Ok(_) => {}
                Err(e) => tracing::debug!("device {path} interface read failed: {e}"),
            }
        }
        Ok(None)
    }

    /// Activate a connection on a device. NOT idempotent: on a device
    /// already running this profile NM deactivates and re-activates it,
    /// which drops the link (#1121) — `apply_profiles` checks the applied
    /// profile first. Use `find_device_by_name` to resolve the device
    /// path first.
    pub async fn activate_connection(
        &self,
        connection: &OwnedObjectPath,
        device: &OwnedObjectPath,
    ) -> Result<OwnedObjectPath, String> {
        let nm = NetworkManagerProxy::new(&self.conn)
            .await
            .map_err(|e| format!("nm proxy: {e}"))?;
        let unspecified =
            zbus::ObjectPath::try_from("/").map_err(|e| format!("unspecified path: {e}"))?;
        let conn_ref = connection.as_ref();
        let dev_ref = device.as_ref();
        nm.activate_connection(&conn_ref, &dev_ref, &unspecified)
            .await
            .map_err(|e| format!("activate_connection: {e}"))
    }

    /// Updating an active profile by ActivateConnection takes its link
    /// down: a bridge loses its externally attached VM ports, a bond or
    /// NIC drops traffic (#1121). Prefer NM's in-place Reapply when this
    /// device is already running the same profile, whatever its type.
    /// Changes NM cannot reapply (e.g. genuinely changed topology) fall
    /// back to the normal activation path.
    ///
    /// Returns `true` when the profile was (re)activated, `false` when it
    /// was reapplied in place without taking the link down.
    async fn apply_connection(
        &self,
        profile: &NmConnection,
        connection: &OwnedObjectPath,
        device: &OwnedObjectPath,
    ) -> Result<bool, String> {
        if device.as_str() != "/" {
            let proxy = DeviceProxy::builder(&self.conn)
                .path(device.clone())
                .build()
                .await
                .map_err(|e| format!("device proxy: {e}"))?;
            if let Ok((applied, version)) = proxy.get_applied_connection(0).await
                && read_string(&applied, "connection", "uuid").as_deref() == Some(&profile.uuid)
            {
                match proxy.reapply(to_settings_dict(profile), version, 0).await {
                    Ok(()) => return Ok(false),
                    Err(error) => tracing::warn!(
                        "profile '{}' cannot be reapplied in place: {error}; activating",
                        profile.id
                    ),
                }
            }
        }
        self.activate_connection(connection, device)
            .await
            .map(|_| true)
    }

    /// UUID of the profile currently applied on `device`, or `None` when
    /// the device is not activated (NM refuses `GetAppliedConnection`
    /// then) or cannot be queried.
    async fn applied_uuid(&self, device: &OwnedObjectPath) -> Option<String> {
        if device.as_str() == "/" {
            return None;
        }
        let proxy = DeviceProxy::builder(&self.conn)
            .path(device.clone())
            .build()
            .await
            .ok()?;
        let (applied, _version) = proxy.get_applied_connection(0).await.ok()?;
        read_string(&applied, "connection", "uuid")
    }
}

/// Read a string field out of a settings dict. Returns None when the
/// section, key, or expected variant type is missing.
fn read_string(settings: &SettingsDict, section: &str, key: &str) -> Option<String> {
    let value = settings.get(section)?.get(key)?;
    let s: &str = value.downcast_ref().ok()?;
    Some(s.to_string())
}

/// One existing NASty-managed NM connection.
#[derive(Debug, Clone)]
pub struct NmExisting {
    pub path: OwnedObjectPath,
    pub id: String,
    pub settings: SettingsDict,
}

// ── Diff ───────────────────────────────────────────────────────

/// Per-id breakdown of what `apply_profiles` would change.  The same
/// data drives both `nm_preview` (read-only) and the actual apply.
#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct NmDiff {
    /// Connection IDs present in the desired set but not currently in
    /// NM — `apply_profiles` calls `Settings.AddConnection` for these.
    pub to_add: Vec<String>,
    /// IDs present in both, but with different settings — `apply_profiles`
    /// calls `Connection.Update`.
    pub to_update: Vec<NmDiffUpdate>,
    /// NASty-managed IDs in NM but not in the desired set — user must
    /// have removed the link.  `apply_profiles` calls `Connection.Delete`.
    pub to_delete: Vec<String>,
    /// Counts for at-a-glance display in the WebUI.
    pub summary: NmDiffSummary,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct NmDiffUpdate {
    pub id: String,
    /// One line per differing top-level section (e.g. `"ipv4"`,
    /// `"bridge"`).  Cheap signal for the UI; the WebUI can render a
    /// richer diff if it wants by re-fetching settings.
    pub changed_sections: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct NmDiffSummary {
    pub add: usize,
    pub update: usize,
    pub delete: usize,
    pub unchanged: usize,
}

/// Compute what would change if the desired profiles were applied.
/// Pure-data once `existing` is fetched — easy to unit-test.
pub fn compute_diff(desired: &[NmConnection], existing: &[NmExisting]) -> NmDiff {
    let mut out = NmDiff::default();
    let existing_by_id: HashMap<&str, &NmExisting> =
        existing.iter().map(|e| (e.id.as_str(), e)).collect();

    let mut seen = std::collections::HashSet::new();
    for desired_conn in desired {
        seen.insert(desired_conn.id.clone());
        match existing_by_id.get(desired_conn.id.as_str()) {
            None => {
                out.to_add.push(desired_conn.id.clone());
                out.summary.add += 1;
            }
            Some(existing_conn) => {
                let desired_dict = to_settings_dict(desired_conn);
                let changed = diff_sections(&desired_dict, &existing_conn.settings);
                if changed.is_empty() {
                    out.summary.unchanged += 1;
                } else {
                    out.to_update.push(NmDiffUpdate {
                        id: desired_conn.id.clone(),
                        changed_sections: changed,
                    });
                    out.summary.update += 1;
                }
            }
        }
    }
    for existing_conn in existing {
        if !seen.contains(&existing_conn.id) {
            out.to_delete.push(existing_conn.id.clone());
            out.summary.delete += 1;
        }
    }
    out
}

/// Every key `to_settings_dict` can emit, by section. Change detection
/// looks at these and nothing else (#1121).
///
/// `GetSettings` returns far more than NASty writes: NM fills in
/// sections NASty never sets (`proxy`, `ethtool`, ...) and keys like
/// `ipv6.addr-gen-mode`, `connection.timestamp` or the legacy
/// `ipv4.addresses` mirror of `address-data`. Comparing whole sections
/// meant every existing profile looked "updated" on every apply, so
/// every engine start rewrote and re-activated every profile, bouncing
/// bonds and bridges. Restricting the comparison to managed keys keeps
/// a real removal visible (a dropped static address is a managed key
/// going away) while ignoring NM's own bookkeeping.
const MANAGED_KEYS: &[(&str, &[&str])] = &[
    (
        "connection",
        &[
            "id",
            "uuid",
            "type",
            "interface-name",
            "autoconnect",
            "controller",
            "port-type",
        ],
    ),
    ("bond", &["options"]),
    (
        "bridge",
        &["stp", "forward-delay", "multicast-snooping", "mac-address"],
    ),
    ("vlan", &["parent", "id"]),
    ("macvlan", &["parent", "mode"]),
    ("infiniband", &["transport-mode", "mtu"]),
    ("802-3-ethernet", &["mtu", "cloned-mac-address"]),
    ("sriov", &["total-vfs", "vfs"]),
    (
        "ipv4",
        &["method", "address-data", "gateway", "dns", "route-data"],
    ),
    (
        "ipv6",
        &["method", "address-data", "gateway", "dns", "route-data"],
    ),
];

/// Names of managed sections that differ between the desired dict `a`
/// and NM's stored dict `b`. Unmanaged sections and keys are ignored;
/// see `MANAGED_KEYS`.
fn diff_sections(a: &SettingsDict, b: &SettingsDict) -> Vec<String> {
    // NM stores no ipv4/ipv6 for a port (a profile with a controller), so the
    // `method=disabled` NASty writes there would read as drift on every apply.
    let port = a
        .get("connection")
        .is_some_and(|c| c.contains_key("controller"));
    MANAGED_KEYS
        .iter()
        .filter(|(section, _)| !(port && matches!(*section, "ipv4" | "ipv6")))
        .filter(|(section, keys)| section_changed(section, keys, a.get(*section), b.get(*section)))
        .map(|(section, _)| (*section).to_string())
        .collect()
}

fn section_changed(
    section: &str,
    keys: &[&str],
    a: Option<&HashMap<String, OwnedVariant>>,
    b: Option<&HashMap<String, OwnedVariant>>,
) -> bool {
    keys.iter().any(|key| {
        let va = a.and_then(|s| managed_value(s, key));
        let vb = b.and_then(|s| managed_value(s, key));
        !managed_value_eq(section, key, va, vb)
    })
}

/// Look up a managed key, accepting the pre-1.46 NM spelling for the
/// controller keys (`master` / `slave-type`), which some NM versions
/// still report instead of, or as well as, the new names.
fn managed_value<'s>(
    section: &'s HashMap<String, OwnedVariant>,
    key: &str,
) -> Option<&'s OwnedVariant> {
    section.get(key).or_else(|| match key {
        "controller" => section.get("master"),
        "port-type" => section.get("slave-type"),
        _ => None,
    })
}

/// Compare one managed key. A key missing on one side matches when the
/// other side holds NM's default for it: `GetSettings` leaves out
/// properties at their default, while `to_settings_dict` writes some
/// defaults explicitly (`autoconnect=true`, `stp=true`, ...).
fn managed_value_eq(
    section: &str,
    key: &str,
    a: Option<&OwnedVariant>,
    b: Option<&OwnedVariant>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(v), None) | (None, Some(v)) => is_nm_default(section, key, v),
        (Some(a), Some(b)) if section == "bond" && key == "options" => {
            // NASty only sets `mode`; NM may add normalized options of
            // its own (e.g. `miimon`), which are not drift.
            bond_mode(a) == bond_mode(b)
        }
        (Some(a), Some(b)) => **a == **b,
    }
}

fn bond_mode(v: &OwnedVariant) -> Option<String> {
    let options = HashMap::<String, String>::try_from(v.try_clone().ok()?).ok()?;
    options.get("mode").cloned()
}

/// True when `v` is the value NM reports a missing key as: its
/// property default, or an empty string/array.
fn is_nm_default(section: &str, key: &str, v: &OwnedVariant) -> bool {
    use zbus::Variant;
    match (section, key, &**v) {
        ("connection", "autoconnect", Variant::Bool(b)) => *b,
        ("bridge", "stp" | "multicast-snooping", Variant::Bool(b)) => *b,
        ("bridge", "forward-delay", Variant::U32(n)) => *n == 15,
        (_, "mtu" | "total-vfs" | "id" | "mode", Variant::U32(n)) => *n == 0,
        (_, _, Variant::Str(s)) => s.is_empty(),
        (_, _, Variant::Array(a)) => a.is_empty(),
        (_, _, Variant::Dict(d)) => d.iter().next().is_none(),
        _ => false,
    }
}

// ── Apply ──────────────────────────────────────────────────────
//
// `apply_profiles` computes the desired-vs-existing diff and issues
// `AddConnection` / `Connection.Update` / `Connection.Delete` for it,
// then activates each enabled connection on its matching device.
// NM is the authoritative apply backend — there's no parallel
// ip-command path to coordinate with.

#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct NmApplyOutcome {
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub deleted: Vec<String>,
    pub unchanged: Vec<String>,
    /// Connection IDs successfully activated or reapplied this apply.
    /// Subset of `added ∪ updated ∪ unchanged` — we only activate enabled
    /// connections that have a matching NM-managed device, and skip
    /// unchanged ones that are already active on it.
    pub activated: Vec<String>,
    /// Per-id error map. Empty on full success. The apply is best-
    /// effort — one failed connection doesn't abort the rest.
    pub errors: HashMap<String, String>,
}

/// Apply a desired profile set to NM.  Computes the diff against the
/// current `nasty-*` connections, then issues `AddConnection` /
/// `Update` / `Delete` calls.  Then activates each enabled connection
/// on its matching device, except unchanged ones the device is already
/// running — NM does NOT no-op ActivateConnection on an active profile;
/// it bounces the link (#1121).
pub async fn apply_profiles(
    client: &NmDbusClient,
    desired: &[NmConnection],
) -> Result<NmApplyOutcome, String> {
    let existing = client.list_nasty_connections().await?;
    let existing_by_id: HashMap<&str, &NmExisting> =
        existing.iter().map(|e| (e.id.as_str(), e)).collect();
    let desired_ids: std::collections::HashSet<&str> =
        desired.iter().map(|d| d.id.as_str()).collect();

    let mut outcome = NmApplyOutcome::default();
    // Connection paths for activation step. Tracked in iteration
    // order so masters get activated before their members would
    // — though NM tolerates either order via the `controller` field
    // on the port profile.
    // The flag is true for added/updated profiles; unchanged ones are
    // only activated when they are not already up (see below).
    let mut activate_targets: Vec<(&NmConnection, OwnedObjectPath, bool)> = Vec::new();

    for d in desired {
        match existing_by_id.get(d.id.as_str()) {
            None => {
                let dict = super::to_settings_dict(d);
                match client.add_connection(dict).await {
                    Ok(path) => {
                        outcome.added.push(d.id.clone());
                        if d.autoconnect {
                            activate_targets.push((d, path, true));
                        }
                    }
                    Err(e) => {
                        outcome.errors.insert(d.id.clone(), e);
                    }
                }
            }
            Some(existing_conn) => {
                let dict = super::to_settings_dict(d);
                if section_changed_any(&dict, &existing_conn.settings) {
                    match client.update_connection(&existing_conn.path, dict).await {
                        Ok(()) => {
                            outcome.updated.push(d.id.clone());
                            if d.autoconnect {
                                activate_targets.push((d, existing_conn.path.clone(), true));
                            }
                        }
                        Err(e) => {
                            outcome.errors.insert(d.id.clone(), e);
                        }
                    }
                } else {
                    outcome.unchanged.push(d.id.clone());
                    if d.autoconnect {
                        activate_targets.push((d, existing_conn.path.clone(), false));
                    }
                }
            }
        }
    }

    // Deletes: any existing nasty-* not in desired.
    for e in &existing {
        if !desired_ids.contains(e.id.as_str()) {
            match client.delete_connection(&e.path).await {
                Ok(()) => outcome.deleted.push(e.id.clone()),
                Err(err) => {
                    outcome.errors.insert(e.id.clone(), err);
                }
            }
        }
    }

    // Software devices may not exist until activation. Passing `/` lets NM
    // create them from the profile; physical NICs still require an exact match.
    //
    // An unchanged profile that its device already has applied is left
    // alone: ActivateConnection on an active bond or ethernet profile is
    // not a no-op, it tears the link down and brings it back (#1121).
    // `reactivated` records links taken down in this pass, so a port
    // whose controller (or a VLAN whose parent) was just reactivated is
    // still brought back up.
    let mut reactivated: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for (profile, conn_path, changed) in &activate_targets {
        let id = &profile.id;
        let device = match client.find_device_by_name(&profile.interface_name).await {
            Ok(device) => {
                match activation_device(profile.conn_type, device, &profile.interface_name) {
                    Ok(device) => device,
                    Err(e) => {
                        outcome.errors.insert(id.clone(), e);
                        continue;
                    }
                }
            }
            Err(e) => {
                outcome.errors.insert(id.clone(), e);
                continue;
            }
        };
        if !changed {
            let applied = client.applied_uuid(&device).await;
            if !needs_activation(profile, applied.as_deref(), &reactivated) {
                tracing::debug!("profile '{id}' already active on its device; leaving it up");
                continue;
            }
        }
        match client.apply_connection(profile, conn_path, &device).await {
            Ok(was_reactivated) => {
                if was_reactivated {
                    reactivated.insert(profile.interface_name.as_str());
                }
                outcome.activated.push(id.clone());
            }
            Err(e) => {
                outcome.errors.insert(id.clone(), format!("activate: {e}"));
            }
        }
    }

    Ok(outcome)
}

/// Whether an unchanged profile has to be activated. It does when its
/// device is not running it, or when a link it depends on (its
/// controller, or the parent of a VLAN/macvlan) was reactivated earlier
/// in the same pass and may have taken it down.
fn needs_activation(
    profile: &NmConnection,
    applied_uuid: Option<&str>,
    reactivated: &std::collections::HashSet<&str>,
) -> bool {
    if applied_uuid != Some(profile.uuid.as_str()) {
        return true;
    }
    let parent = match &profile.type_specific {
        super::NmTypeSpecific::Vlan { parent, .. }
        | super::NmTypeSpecific::Macvlan { parent, .. } => Some(parent.as_str()),
        _ => None,
    };
    profile
        .controller
        .as_deref()
        .into_iter()
        .chain(parent)
        .any(|dep| reactivated.contains(dep))
}

fn activation_device(
    kind: NmConnectionType,
    existing: Option<OwnedObjectPath>,
    iface: &str,
) -> Result<OwnedObjectPath, String> {
    if let Some(device) = existing {
        return Ok(device);
    }
    match kind {
        NmConnectionType::Bridge
        | NmConnectionType::Bond
        | NmConnectionType::Vlan
        | NmConnectionType::Macvlan => {
            Ok(OwnedObjectPath::try_from("/").expect("root is a valid D-Bus path"))
        }
        NmConnectionType::Ethernet | NmConnectionType::Infiniband => {
            Err(format!("no NM-managed device matches interface '{iface}'"))
        }
    }
}

/// Quick "any section differs" check, mirroring `diff_sections`. Returns
/// true if either dict has a section the other lacks, or any shared
/// section disagrees on contents (compared via Debug repr — same
/// caveat as `compute_diff`).
fn section_changed_any(a: &SettingsDict, b: &SettingsDict) -> bool {
    !diff_sections(a, b).is_empty()
}

// ── Tests ──────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::nm::{
        NmConnection, NmConnectionType, NmIpMethod, NmIpSettings, NmTypeSpecific,
    };

    #[test]
    fn missing_software_devices_are_created_by_activation() {
        for kind in [
            NmConnectionType::Bridge,
            NmConnectionType::Bond,
            NmConnectionType::Vlan,
            NmConnectionType::Macvlan,
        ] {
            assert_eq!(
                activation_device(kind, None, "new-device")
                    .unwrap()
                    .as_str(),
                "/"
            );
        }
    }

    #[test]
    fn activation_preserves_existing_devices_and_rejects_missing_physical_nics() {
        for kind in [
            NmConnectionType::Ethernet,
            NmConnectionType::Infiniband,
            NmConnectionType::Bridge,
        ] {
            let path =
                OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/Devices/1").unwrap();
            assert_eq!(
                activation_device(kind, Some(path.clone()), "eth0").unwrap(),
                path
            );
        }
        for kind in [NmConnectionType::Ethernet, NmConnectionType::Infiniband] {
            assert!(
                activation_device(kind, None, "eth0")
                    .unwrap_err()
                    .contains("eth0")
            );
        }
    }

    #[test]
    fn unchanged_active_profiles_are_not_reactivated() {
        let none = std::collections::HashSet::new();
        let p = bond_profile();
        assert!(!needs_activation(&p, Some(&p.uuid), &none));
        // Down, or running some other profile: bring it up.
        assert!(needs_activation(&p, None, &none));
        assert!(needs_activation(&p, Some("other-uuid"), &none));
    }

    #[test]
    fn unchanged_dependents_follow_a_reactivated_link() {
        let mut port = ethernet_profile("nasty-eth0");
        port.controller = Some("bond0".into());
        port.port_type = Some("bond".into());
        let vlan = NmConnection {
            conn_type: NmConnectionType::Vlan,
            interface_name: "bond0.10".into(),
            type_specific: NmTypeSpecific::Vlan {
                parent: "bond0".into(),
                id: 10,
            },
            ..ethernet_profile("nasty-bond0.10")
        };
        let bond_down: std::collections::HashSet<&str> = ["bond0"].into();
        let other_down: std::collections::HashSet<&str> = ["br9"].into();
        for p in [&port, &vlan] {
            assert!(needs_activation(p, Some(&p.uuid), &bond_down), "{}", p.id);
            assert!(!needs_activation(p, Some(&p.uuid), &other_down), "{}", p.id);
        }
    }

    fn ethernet_profile(id: &str) -> NmConnection {
        NmConnection {
            sriov_num_vfs: None,
            vfs: Vec::new(),
            id: id.into(),
            uuid: format!("uuid-for-{id}"),
            conn_type: NmConnectionType::Ethernet,
            interface_name: id.trim_start_matches("nasty-").into(),
            controller: None,
            port_type: None,
            mtu: None,
            mac: None,
            autoconnect: true,
            ipv4: NmIpSettings {
                method: NmIpMethod::Auto,
                ..Default::default()
            },
            ipv6: NmIpSettings::default(),
            type_specific: NmTypeSpecific::None,
        }
    }

    #[test]
    fn diff_empty_when_nothing_exists_and_nothing_desired() {
        let d = compute_diff(&[], &[]);
        assert_eq!(d.summary.add, 0);
        assert_eq!(d.summary.update, 0);
        assert_eq!(d.summary.delete, 0);
        assert_eq!(d.summary.unchanged, 0);
    }

    #[test]
    fn diff_lists_new_profiles_as_add() {
        let d = compute_diff(&[ethernet_profile("nasty-eth0")], &[]);
        assert_eq!(d.to_add, vec!["nasty-eth0".to_string()]);
        assert_eq!(d.summary.add, 1);
    }

    #[test]
    fn diff_lists_orphaned_existing_as_delete() {
        // A nasty-* connection in NM that's no longer in our desired
        // set — the user removed the link.
        let existing = NmExisting {
            path: OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/Settings/1").unwrap(),
            id: "nasty-old".into(),
            settings: HashMap::new(),
        };
        let d = compute_diff(&[], &[existing]);
        assert_eq!(d.to_delete, vec!["nasty-old".to_string()]);
        assert_eq!(d.summary.delete, 1);
    }

    #[test]
    fn diff_reports_unchanged_when_settings_match() {
        // Existing connection with identical settings to the desired
        // profile should be classified as unchanged.
        let desired = ethernet_profile("nasty-eth0");
        let existing = NmExisting {
            path: OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/Settings/1").unwrap(),
            id: "nasty-eth0".into(),
            settings: to_settings_dict(&desired),
        };
        let d = compute_diff(&[desired], &[existing]);
        assert_eq!(d.summary.unchanged, 1);
        assert_eq!(d.summary.update, 0);
        assert!(d.to_update.is_empty());
    }

    fn ov<T: Into<zbus::Variant<'static>>>(v: T) -> OwnedVariant {
        OwnedVariant::try_from(v.into()).unwrap()
    }

    fn existing(id: &str, settings: SettingsDict) -> NmExisting {
        NmExisting {
            path: OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/Settings/1").unwrap(),
            id: id.into(),
            settings,
        }
    }

    fn bond_profile() -> NmConnection {
        NmConnection {
            conn_type: NmConnectionType::Bond,
            interface_name: "bond0".into(),
            mtu: Some(9000),
            ipv4: NmIpSettings {
                method: NmIpMethod::Manual,
                addresses: vec!["10.0.0.5/24".into(), "10.0.1.5/24".into()],
                gateway: Some("10.0.0.1".into()),
                dns: vec!["10.0.0.53".into()],
                ..Default::default()
            },
            type_specific: NmTypeSpecific::Bond {
                mode: "802.3ad".into(),
            },
            ..ethernet_profile("nasty-bond0")
        }
    }

    fn bridge_port_profile() -> NmConnection {
        NmConnection {
            conn_type: NmConnectionType::Bridge,
            interface_name: "br0".into(),
            controller: None,
            type_specific: NmTypeSpecific::Bridge {
                stp: true,
                forward_delay: None,
            },
            ..ethernet_profile("nasty-br0")
        }
    }

    /// What NM's `GetSettings` hands back for a profile NASty wrote:
    /// default-valued keys dropped, NM's own sections and keys added.
    fn as_nm_reports_it(p: &NmConnection) -> SettingsDict {
        let mut s = to_settings_dict(p);
        let conn = s.get_mut("connection").unwrap();
        conn.remove("autoconnect");
        conn.insert("timestamp".into(), ov(1_766_300_000u64));
        conn.insert("permissions".into(), ov(Vec::<String>::new()));
        if let Some(bridge) = s.get_mut("bridge") {
            bridge.remove("stp");
            bridge.insert("priority".into(), ov(32768u32));
        }
        if let Some(bond) = s.get_mut("bond") {
            let mut options = HashMap::<String, String>::new();
            options.insert("mode".into(), "802.3ad".into());
            options.insert("miimon".into(), "100".into());
            bond.insert("options".into(), ov(options));
        }
        let v4 = s.get_mut("ipv4").unwrap();
        v4.insert("addresses".into(), ov(vec![vec![0u32, 24, 0]]));
        v4.insert("dns-search".into(), ov(Vec::<String>::new()));
        let v6 = s.get_mut("ipv6").unwrap();
        v6.insert("addr-gen-mode".into(), ov(1i32));
        s.insert("proxy".into(), HashMap::new());
        let mut eth = s.remove("802-3-ethernet").unwrap_or_default();
        eth.insert("auto-negotiate".into(), ov(false));
        s.insert("802-3-ethernet".into(), eth);
        s
    }

    #[test]
    fn diff_ignores_nm_defaults_and_bookkeeping() {
        // #1121: NM's view of an untouched profile must read as unchanged,
        // or every engine start re-activates (and bounces) every link.
        for p in [
            ethernet_profile("nasty-eth0"),
            bond_profile(),
            bridge_port_profile(),
        ] {
            let d = compute_diff(
                std::slice::from_ref(&p),
                &[existing(&p.id, as_nm_reports_it(&p))],
            );
            assert_eq!(
                d.summary.unchanged, 1,
                "{} flagged as changed: {:?}",
                p.id, d.to_update
            );
        }
    }

    #[test]
    fn diff_ignores_ip_sections_nm_drops_from_ports() {
        // NM 1.56 keeps no ipv4/ipv6 on a port: a bond member, or a bond
        // that is itself a bridge port. Seen on a live bond0-in-br0 box.
        let disabled = NmIpSettings {
            method: NmIpMethod::Disabled,
            ..Default::default()
        };
        let mut member = ethernet_profile("nasty-ens19");
        member.controller = Some("bond0".into());
        member.port_type = Some("bond".into());
        let mut bond = bond_profile();
        bond.controller = Some("br0".into());
        bond.port_type = Some("bridge".into());
        for mut p in [member, bond] {
            p.ipv4 = disabled.clone();
            p.ipv6 = disabled.clone();
            let mut s = as_nm_reports_it(&p);
            s.remove("ipv4");
            s.remove("ipv6");
            let d = compute_diff(std::slice::from_ref(&p), &[existing(&p.id, s)]);
            assert_eq!(d.summary.unchanged, 1, "{}: {:?}", p.id, d.to_update);
        }
        // A standalone link that lost its IP sections is still drift.
        let p = ethernet_profile("nasty-eth0");
        let mut s = as_nm_reports_it(&p);
        s.remove("ipv4");
        assert_eq!(
            compute_diff(std::slice::from_ref(&p), &[existing(&p.id, s)])
                .summary
                .update,
            1
        );
    }

    #[test]
    fn diff_accepts_legacy_controller_keys() {
        let mut p = ethernet_profile("nasty-eth0");
        p.controller = Some("bond0".into());
        p.port_type = Some("bond".into());
        let mut s = as_nm_reports_it(&p);
        let conn = s.get_mut("connection").unwrap();
        let controller = conn.remove("controller").unwrap();
        let port_type = conn.remove("port-type").unwrap();
        conn.insert("master".into(), controller);
        conn.insert("slave-type".into(), port_type);
        let d = compute_diff(&[p.clone()], &[existing(&p.id, s)]);
        assert_eq!(d.summary.unchanged, 1, "{:?}", d.to_update);
    }

    #[test]
    fn diff_flags_removed_address_mtu_and_bond_mode() {
        let desired = bond_profile();

        let mut extra_addr = bond_profile();
        extra_addr.ipv4.addresses.push("10.0.2.5/24".into());
        let mut old_mtu = bond_profile();
        old_mtu.mtu = Some(1500);
        let mut no_gateway_desired = bond_profile();
        no_gateway_desired.ipv4.gateway = None;

        let cases = [
            (desired.clone(), extra_addr, "ipv4"),
            (desired.clone(), old_mtu, "802-3-ethernet"),
            (no_gateway_desired, desired.clone(), "ipv4"),
        ];
        for (want, have, section) in cases {
            let d = compute_diff(
                std::slice::from_ref(&want),
                &[existing(&want.id, as_nm_reports_it(&have))],
            );
            assert_eq!(d.summary.update, 1, "expected a change in {section}");
            assert!(
                d.to_update[0]
                    .changed_sections
                    .contains(&section.to_string()),
                "expected {section}; got {:?}",
                d.to_update[0].changed_sections
            );
        }

        let mut s = as_nm_reports_it(&desired);
        let mut options = HashMap::<String, String>::new();
        options.insert("mode".into(), "active-backup".into());
        s.get_mut("bond")
            .unwrap()
            .insert("options".into(), ov(options));
        let d = compute_diff(std::slice::from_ref(&desired), &[existing(&desired.id, s)]);
        assert_eq!(d.to_update[0].changed_sections, vec!["bond".to_string()]);
    }

    #[test]
    fn diff_flags_non_default_autoconnect_and_stp_drift() {
        // Missing-means-default must not hide a real change: NM holding
        // autoconnect=false or stp=false while NASty wants true.
        let p = bridge_port_profile();
        let mut s = as_nm_reports_it(&p);
        s.get_mut("connection")
            .unwrap()
            .insert("autoconnect".into(), ov(false));
        s.get_mut("bridge").unwrap().insert("stp".into(), ov(false));
        let d = compute_diff(std::slice::from_ref(&p), &[existing(&p.id, s)]);
        assert_eq!(
            d.to_update[0].changed_sections,
            vec!["connection".to_string(), "bridge".to_string()]
        );
    }

    #[test]
    fn diff_reports_changed_section_when_settings_differ() {
        // Existing has IPv4 manual; desired is auto. The diff should
        // flag `ipv4` as the changed section.
        let mut desired = ethernet_profile("nasty-eth0");
        desired.ipv4.method = NmIpMethod::Auto;

        let mut existing_profile = ethernet_profile("nasty-eth0");
        existing_profile.ipv4.method = NmIpMethod::Manual;
        existing_profile.ipv4.addresses = vec!["10.0.0.5/24".into()];

        let existing = NmExisting {
            path: OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/Settings/1").unwrap(),
            id: "nasty-eth0".into(),
            settings: to_settings_dict(&existing_profile),
        };
        let d = compute_diff(&[desired], &[existing]);
        assert_eq!(d.summary.update, 1);
        assert_eq!(d.to_update[0].id, "nasty-eth0");
        assert!(
            d.to_update[0]
                .changed_sections
                .contains(&"ipv4".to_string()),
            "ipv4 should be flagged as changed; got {:?}",
            d.to_update[0].changed_sections
        );
    }
}
