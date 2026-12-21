//! Method registry data — metadata for every RPC method declared in this
//! crate's router. See `super` for type definitions and the public surface.

use schemars::{JsonSchema, SchemaGenerator};
use serde::Deserialize;
use serde_json::Value;

use super::{Method, MethodParams, MethodRole, ad_hoc_one, ad_hoc_two, gen_schema};
use crate::auth::{ApiToken, ApiTokenInfo, Role, UserInfo};
use crate::fs_dependents::FsDependents;
use crate::guestshare::{CreateGuestShareRequest, CreateGuestShareResult, GuestShareInfo};
use crate::router::{CreateVmDiskRequest, VmDiskCandidate};
use crate::subvolume_dependents::SubvolumeDependents;
use nasty_apps::{
    App, AppConfig, AppIngress, AppStats, AppdataRelocateStatus, AppsStatus, CaddyRouteSummary,
    CheckComposeRequest, CheckComposeResult, CheckDevicesRequest, CheckPortsRequest,
    CheckVolumesRequest, ComposeContent, ComposeStartupEntry, CreateRegistryCredentialRequest,
    DeviceMissing, EnableAppsRequest, FixVolumePermsRequest, ImageInspectResult, InstallAppRequest,
    InstallComposeRequest, ManagedNetwork, NetworkSummary, PortConflict, PruneResult,
    RegistryCredential, SetComposeStartupRequest, SetIngressRequest,
    UpdateRegistryCredentialRequest, VolumeMismatch,
};
use nasty_backup::{BackupProfile, BackupScheduleEntry, BackupSnapshot, BackupStatus};
use nasty_sharing::iscsi::{
    AddAclRequest, AddLunRequest, AddPortalRequest, CreateTargetRequest, DeleteTargetRequest,
    IscsiTarget, RemoveAclRequest, RemoveLunRequest, RemovePortalRequest, RepairLunRequest,
    SetPortalsRequest,
};
use nasty_sharing::nfs::{
    CreateNfsShareRequest, DeleteNfsShareRequest, NfsShare, UpdateNfsShareRequest,
};
use nasty_sharing::nvmeof::{
    AddHostRequest, AddNamespaceRequest, AddPortRequest, CreateSubsystemRequest,
    DeleteSubsystemRequest, NvmeofSubsystem, RemoveHostRequest, RemoveNamespaceRequest,
    RemovePortRequest, RepairNamespaceRequest,
};
use nasty_sharing::smb::{
    CreateSmbShareRequest, CreateSmbUserRequest, DeleteSmbShareRequest, SmbGroup, SmbShare,
    SmbUser, UpdateSmbShareRequest,
};
use nasty_storage::disk_type::DiskTypeUpdate;
use nasty_storage::filesystem::{
    BlockDevice, CreateFilesystemRequest, DestroyFilesystemRequest, DeviceActionRequest,
    DeviceAddRequest, DeviceSetLabelRequest, DeviceSetStateRequest, Filesystem,
    ForgetUnavailableRequest, FsUsage, FsckStatus, ReconcileStatus, ScrubCancelRequest,
    ScrubStatus, TpmBindStatus, UnavailableFilesystem, UpdateFilesystemOptionsRequest,
};
use nasty_storage::io_scheduler::{IoSchedulerResult, IoSchedulerUpdate};
use nasty_storage::scrub_scheduler::{ScrubScheduleStatus, ScrubScheduleUpdate};
use nasty_storage::spindown::{SpindownResult, SpindownUpdate};
use nasty_storage::subvolume::{
    CloneSnapshotRequest, CloneSubvolumeRequest, CreateSnapshotRequest, CreateSubvolumeRequest,
    DeleteSnapshotRequest, DeleteSubvolumeRequest, FindByPropertyRequest, RemovePropertiesRequest,
    ResizeSubvolumeRequest, RollbackResult, RollbackSnapshotRequest, SetPropertiesRequest,
    Snapshot, Subvolume, UpdateSubvolumeRequest,
};
use nasty_system::alerts::{AlertAcknowledgement, AlertOccurrence, AlertRule, AlertRuleUpdate};
use nasty_system::dc::{DcPrincipal, DcStatus, DemoteRequest, ProvisionRequest};
use nasty_system::domain::{DomainPrincipal, DomainStatus, JoinDomainRequest, LeaveDomainRequest};
use nasty_system::firewall::FirewallStatus;
use nasty_system::firmware::{FirmwareConstraints, FirmwareDevice, FirmwareUpdateResult};
use nasty_system::guest_tools::{GuestToolsStatus, GuestToolsUpdate};
use nasty_system::hardware::{HardwareSummary, IommuGroup};
use nasty_system::network::nm::dbus::{NmApplyOutcome, NmDiff};
use nasty_system::network::{ConfirmRequest, NetworkConfig, NetworkPendingTxn};
use nasty_system::notifications::{ChannelType, NotificationConfig};
use nasty_system::nut::{NutApplyStatus, NutConfig, NutConfigUpdate, UpsStatus};
use nasty_system::passthrough::{PassthroughConfig, PassthroughUpdate};
use nasty_system::protocol::ProtocolStatus;
use nasty_system::rdma::{RdmaSetRequest, RdmaStatus};
use nasty_system::secure_boot::ReadinessReport;
use nasty_system::secure_boot_enrollment::{EnrollmentState, EnrollmentStatusResponse};
use nasty_system::settings::{AcmeStatus, HostTlsStatus, OidcSettings, Settings, SettingsUpdate};
use nasty_system::tailscale::{TailscaleConnectRequest, TailscaleRoutesRequest, TailscaleStatus};
use nasty_system::tuning::{TuningConfig, TuningUpdate};
use nasty_system::update::{
    Generation, ReleaseChannel, UpdateBuildDirConfig, UpdateInfo, UpdateStatus, VersionInfo,
    VersionSwitchRequest, VersionTaggedReleaseStatus,
};
use nasty_system::watchdog::{WatchdogConfig, WatchdogConfigUpdate};
use nasty_system::{DiskHealth, Operation, SystemHealth, SystemInfo, SystemStats, SystemStatus};
use nasty_vm::{
    CloneVmRequest, CreateVmRequest, SnapshotVmRequest, UpdateVmRequest, VmCapabilities, VmConfig,
    VmDiskSubvolume, VmStatus,
};

/// Mirror of the anonymous inline `struct P` in `router/auth.rs` that
/// `auth.create_user` parses. Defined here for `JsonSchema` derivation —
/// drift risk is low because the inline struct is one place and this is one
/// place, both tiny.
#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)] // Used via JsonSchema derivation, never deserialized in this crate.
pub struct CreateUserRequest {
    /// Login username for the new user.
    pub username: String,
    /// Initial password for the new user.
    pub password: String,
    /// Role to assign to the new user.
    pub role: Role,
    /// Required SMB/local or domain principal for Role::User; omitted for
    /// management roles.
    pub file_principal: Option<String>,
}

/// Mirror of the anonymous inline `struct P` in `router/auth.rs` that
/// `auth.change_password` parses.
#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)] // Used via JsonSchema derivation, never deserialized in this crate.
pub struct ChangePasswordRequest {
    /// Username of the account to update.
    pub username: String,
    /// New password to set.
    pub new_password: String,
}

/// Mirror of the inline params struct for `auth.oidc.test`.
#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
pub struct OidcTestClaims {
    /// Sample IdP claims to feed through the role-mapping policy.
    pub claims: Value,
}

/// Mirror of the inline params struct for `auth.webauthn.register.start`.
#[derive(Deserialize, JsonSchema)]
#[allow(dead_code)]
pub struct WebauthnRegisterStartRequest {
    /// Operator-facing label for the new credential ("YubiKey", "Phone", …).
    pub label: String,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct AuthMeResult {
    username: String,
    role: Role,
    file_principal: Option<String>,
    scoped: bool,
}

pub(super) fn registry(generator: &mut SchemaGenerator) -> Vec<(&'static str, Vec<Method>)> {
    vec![
        (
            "Authentication",
            vec![
                Method {
                    name: "auth.me",
                    desc: "Return the current session's username, role, and whether its credential is resource-scoped.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<AuthMeResult>(generator)),
                },
                Method {
                    name: "auth.logout",
                    desc: "Invalidate the current session token.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: None,
                },
                Method {
                    name: "auth.change_password",
                    desc: "Change a user's password. Admins can change any user; users can change their own.",
                    role: MethodRole::Any,
                    params: MethodParams::Schema(gen_schema::<ChangePasswordRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "auth.create_user",
                    desc: "Create a new local user account.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<CreateUserRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "auth.delete_user",
                    desc: "Delete a user. Cannot delete your own account.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "username",
                        "Login username of the account to delete.",
                    )),
                    result: None,
                },
                Method {
                    name: "auth.list_users",
                    desc: "List all users (no password hashes).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<UserInfo>>(generator)),
                },
                Method {
                    name: "auth.token.list",
                    desc: "List all API tokens (without token values).",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<ApiTokenInfo>>(generator)),
                },
                Method {
                    name: "auth.token.create",
                    desc: "Create a long-lived API token. Returns the token value — shown only once.",
                    role: MethodRole::Admin,
                    // BUGFIX: docs said "pool" but the runtime parses
                    // "filesystem" (router/auth.rs auth.token.create struct).
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "name": {"type": "string", "description": "Human-readable token name."},
                            "role": {"$ref": "#/$defs/Role"},
                            "filesystem": {"type": "string", "description": "If set, the token can only see subvolumes in this filesystem."},
                            "expires_in_secs": {"type": "integer", "minimum": 0, "description": "Seconds until the token expires. Omit for a non-expiring token."}
                        },
                        "required": ["name", "role"]
                    })),
                    result: Some(gen_schema::<ApiToken>(generator)),
                },
                Method {
                    name: "auth.token.delete",
                    desc: "Delete an API token by ID.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Unique token identifier.")),
                    result: None,
                },
            ],
        ),
        (
            "System",
            vec![
                Method {
                    name: "system.info",
                    desc: "Return hostname, OS version, uptime, bcachefs-tools version info.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<SystemInfo>(generator)),
                },
                Method {
                    name: "system.health",
                    desc: "Return health status of all systemd services.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<SystemHealth>(generator)),
                },
                Method {
                    name: "system.status",
                    desc: "Aggregated system status for the sidebar band (#528): one level (healthy / activity / critical), a headline, the in-progress array operations (device evacuation, scrub, reconcile), and active alert counts. Cached ~10s. Requires an unscoped session.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<SystemStatus>(generator)),
                },
                Method {
                    name: "system.operations.list",
                    desc: "List controllable data operations across mounted filesystems for the Operations panel (#553): per-pool scrubs (start when idle, cancel when running), device evacuations (cancel while draining, with an idle acknowledgement when none run), and the pausable background jobs reconcile and copygc, each with the action the UI can take. Filesystem-scoped sessions see only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<Operation>>(generator)),
                },
                Method {
                    name: "system.custom_config.get",
                    desc: "Read /etc/nixos/custom.nix — the operator's own NixOS overlay (advanced, edited from the terminal). Returns whether the file exists and its contents for a read-only WebUI view; NASty never writes this file, so anything in it survives upgrades.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(gen_schema::<nasty_system::CustomConfig>(generator)),
                },
                Method {
                    name: "system.stats",
                    desc: "Return current CPU, memory, network interface, and disk I/O statistics.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<SystemStats>(generator)),
                },
                Method {
                    name: "system.disks",
                    desc: "Return S.M.A.R.T. health data for all drives. Requires SMART protocol to be enabled.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<DiskHealth>>(generator)),
                },
                Method {
                    name: "system.disk.locate",
                    desc: "Light (or turn off) the locate LED of an SES enclosure bay, addressed by the `enclosure_id` and `enclosure_component` that `system.disks` reports for the drive. A lit LED turns itself off after 30 seconds; calling again with `enabled: true` restarts the 30 seconds. Drives outside an SES enclosure have no bay to light.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<
                        nasty_common::enclosure::LocateRequest,
                    >(generator)),
                    result: None,
                },
                Method {
                    name: "system.alerts",
                    desc: "Evaluate alert rules against current system state and return any active alerts. Requires an unscoped session.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<AlertOccurrence>>(generator)),
                },
                Method {
                    name: "system.reboot",
                    desc: "Reboot the system.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: None,
                },
                Method {
                    name: "system.maintenance.enter",
                    desc: "Persist storage maintenance mode and reboot. Data pools and consumers, including the engine/WebUI, stay disabled until an explicit SSH/console exit. Requires a root-equivalent administrator session.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: None,
                },
                Method {
                    name: "system.shutdown",
                    desc: "Shut down the system.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: None,
                },
            ],
        ),
        (
            "System Update",
            vec![
                Method {
                    name: "system.update.version",
                    desc: "Return current version and latest available version.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<UpdateInfo>(generator)),
                },
                Method {
                    name: "system.update.check",
                    desc: "Check for available updates against the upstream repository.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<UpdateInfo>(generator)),
                },
                Method {
                    name: "system.update.check_cached",
                    desc: "Check for available updates, reusing an appliance-wide result for up to five minutes.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<UpdateInfo>(generator)),
                },
                Method {
                    name: "system.update.apply",
                    desc: "Fetch and apply the latest NixOS generation. Runs `nixos-rebuild switch` in the background.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: None,
                },
                Method {
                    name: "system.update.rollback",
                    desc: "Roll back to the previous NixOS generation.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: None,
                },
                Method {
                    name: "system.update.status",
                    desc: "Return the current update operation status and log.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<UpdateStatus>(generator)),
                },
                Method {
                    name: "system.update.build_dir.get",
                    desc: "Return the configured Nix build-dir spillover path (if any) plus the live list of mounted bcachefs pools eligible to host the sandbox. Useful on small-rootfs installs where the default `/tmp` (tmpfs) doesn't have room for kernel-module / Rust compile sandboxes.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<UpdateBuildDirConfig>(generator)),
                },
                Method {
                    name: "system.update.build_dir.set",
                    desc: "Set or clear the Nix build-dir spillover path. Pass `{\"path\": \"/fs/<pool>\"}` to enable (must match one of the mounted bcachefs pools reported by `build_dir.get`) or `{\"path\": null}` to disable. When set, the engine runs upgrade scripts with `NIX_REMOTE=local` and `--option build-dir <pool>/.nasty-nix-build` so the sandbox spills onto bcachefs instead of tmpfs/root.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "path": {"type": ["string", "null"], "description": "Filesystem mount path to use as the Nix sandbox spillover, or null to disable."}
                        },
                        "required": ["path"]
                    })),
                    result: Some(gen_schema::<UpdateBuildDirConfig>(generator)),
                },
                Method {
                    name: "system.version.get",
                    desc: "Return exact input URLs from `/etc/nixos/flake.nix` and locked revs from `/etc/nixos/flake.lock` for the Version page.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<VersionInfo>(generator)),
                },
                Method {
                    name: "system.version.tagged_release_notice",
                    desc: "Return the latest official tagged release and whether the current `nasty.url` already matches its standard `github:nasty-project/nasty/vX.Y.Z` form.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<VersionTaggedReleaseStatus>(generator)),
                },
                Method {
                    name: "system.version.upgrade_tagged_release",
                    desc: "Bootstrap a new wrapper `flake.nix` from the latest official tagged release template and start a switch rebuild.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: None,
                },
                Method {
                    name: "system.version.switch",
                    desc: "Update selected flake inputs on the installed system and rebuild only if `flake.lock` changed.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<VersionSwitchRequest>(generator)),
                    result: None,
                },
            ],
        ),
        (
            "Settings",
            vec![
                Method {
                    name: "system.settings.get",
                    desc: "Return current system settings.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Settings>(generator)),
                },
                Method {
                    name: "system.settings.update",
                    desc: "Update system settings. Only provided fields are changed.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<SettingsUpdate>(generator)),
                    result: Some(gen_schema::<Settings>(generator)),
                },
                Method {
                    name: "system.settings.timezones",
                    desc: "Return list of valid IANA timezone strings.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<String>>(generator)),
                },
                Method {
                    name: "system.webui.get",
                    desc: "Return confirmed WebUI ports and a pending 30-second confirm-or-rollback transaction. Unscoped admin only.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(gen_schema::<nasty_system::webui::ListenerState>(generator)),
                },
                Method {
                    name: "system.diagnostics.report",
                    desc: "Preview bounded local performance timings without raw logs or identifiers. Unscoped admin only.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(serde_json::json!({"type": "object"})),
                },
                Method {
                    name: "system.diagnostics.capture",
                    desc: "Enable detailed subprocess timing for 15 minutes, or stop it. Nothing is uploaded. Unscoped admin only.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(
                        serde_json::json!({"type": "object", "properties": {"enabled": {"type": "boolean"}}, "required": ["enabled"]}),
                    ),
                    result: Some(serde_json::json!({"type": "object"})),
                },
                Method {
                    name: "system.diagnostics.clear",
                    desc: "Clear local performance history. Unscoped admin only.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(serde_json::json!({"type": "object"})),
                },
                Method {
                    name: "system.diagnostics.capture_reboot",
                    desc: "Opt in to OS-disk timing checkpoints for 30 minutes across reboot. Retain up to 3 engine sessions for 24 hours; no uploads. Unscoped admin only.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(
                        serde_json::json!({"type": "object", "properties": {"enabled": {"type": "boolean"}}, "required": ["enabled"]}),
                    ),
                    result: Some(serde_json::json!({"type": "object"})),
                },
                Method {
                    name: "system.webui.update",
                    desc: "Apply HTTPS and optional HTTP redirect ports with firewall reconciliation. Confirm within 30 seconds or revert. HTTP null disables the redirect listener.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<nasty_system::webui::ListenerPorts>(
                        generator,
                    )),
                    result: Some(gen_schema::<nasty_system::webui::ListenerState>(generator)),
                },
                Method {
                    name: "system.webui.confirm",
                    desc: "Confirm a pending WebUI listener transaction after verifying the new HTTPS URL is reachable.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "txn_id",
                        "Pending transaction identifier.",
                    )),
                    result: Some(gen_schema::<nasty_system::webui::ListenerState>(generator)),
                },
                Method {
                    name: "system.webui.rollback",
                    desc: "Restore confirmed WebUI listeners and firewall ports immediately.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(gen_schema::<nasty_system::webui::ListenerState>(generator)),
                },
            ],
        ),
        (
            "Network",
            vec![
                Method {
                    name: "system.network.get",
                    desc: "Return current network configuration including live interface state.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<NetworkConfig>(generator)),
                },
                Method {
                    name: "system.network.update",
                    desc: "Update network configuration (DHCP or static). Applied immediately without rebooting.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<NetworkConfig>(generator)),
                    result: None,
                },
            ],
        ),
        (
            "Protocols & Services",
            vec![
                Method {
                    name: "service.protocol.list",
                    desc: "List all protocols and their current status.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<ProtocolStatus>>(generator)),
                },
                Method {
                    name: "service.protocol.enable",
                    desc: "Enable a protocol or system service. Share protocols (`nfs`, `smb`, `iscsi`, `nvmeof`) require an unscoped Operator; system services (`nut`, `ssh`, `avahi`, `smart`, `watchdog`, `rest-server`) require an unscoped Admin.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "name",
                        "Service name (nfs, smb, iscsi, nvmeof, nut, ssh, avahi, smart, watchdog, rest-server).",
                    )),
                    result: Some(gen_schema::<ProtocolStatus>(generator)),
                },
                Method {
                    name: "service.protocol.disable",
                    desc: "Disable a protocol or system service. Share protocols require an unscoped Operator; system services require an unscoped Admin.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "name",
                        "Service name (nfs, smb, iscsi, nvmeof, nut, ssh, avahi, smart, watchdog, rest-server).",
                    )),
                    result: Some(gen_schema::<ProtocolStatus>(generator)),
                },
            ],
        ),
        (
            "Alert Rules",
            vec![
                Method {
                    name: "alert.acknowledge",
                    desc: "Acknowledge one active alert occurrence until its condition resolves. Requires an unscoped session.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "instance_id",
                        "Opaque active alert occurrence identifier.",
                    )),
                    result: Some(gen_schema::<AlertAcknowledgement>(generator)),
                },
                Method {
                    name: "alert.rules.list",
                    desc: "List all alert rules. Requires an unscoped session.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<AlertRule>>(generator)),
                },
                Method {
                    name: "alert.rules.create",
                    desc: "Create a new alert rule. Requires an unscoped session.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<AlertRule>(generator)),
                    result: Some(gen_schema::<AlertRule>(generator)),
                },
                Method {
                    name: "alert.rules.update",
                    desc: "Update an existing alert rule. Only provided fields are changed. Requires an unscoped session.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<AlertRuleUpdate>(generator)),
                    result: Some(gen_schema::<AlertRule>(generator)),
                },
                Method {
                    name: "alert.rules.delete",
                    desc: "Delete an alert rule by ID. Requires an unscoped session.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Unique rule identifier.")),
                    result: None,
                },
            ],
        ),
        (
            "Block Devices",
            vec![
                Method {
                    name: "device.list",
                    desc: "List all block devices and partitions visible to the system. Requires an unscoped session.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<BlockDevice>>(generator)),
                },
                Method {
                    name: "device.wipe",
                    desc: "Prepare a whole disk (requires an inspected snapshot) or clear a partition's signatures. Rejects mounted, held, swap, and registered filesystem devices.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<
                        nasty_storage::filesystem::DeviceWipeRequest,
                    >(generator)),
                    result: None,
                },
                Method {
                    name: "device.prepare.inspect",
                    desc: "Inspect whole disks for explicit confirmation before destructive preparation. Rejects in-use devices.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<
                        nasty_storage::filesystem::DiskInspectRequest,
                    >(generator)),
                    result: Some(
                        gen_schema::<Vec<nasty_storage::filesystem::DiskPreparation>>(generator),
                    ),
                },
                Method {
                    name: "device.set_type",
                    desc: "Manually override a disk's type (ssd/hdd/nvme), or 'auto' to clear. For VMs where lsblk's rotational bit is wrong. Anchored to a stable by-id/by-path key so it survives reboots and /dev re-lettering.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<DiskTypeUpdate>(generator)),
                    result: None,
                },
                Method {
                    name: "device.external.list",
                    desc: "List drives outside any pool that can be mounted read-only for copying (#1080): exFAT, FAT, NTFS or ext on a disk with nothing else in use. Requires an unscoped session.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<nasty_storage::external::ExternalDrive>>(
                        generator,
                    )),
                },
                Method {
                    name: "device.external.mount",
                    desc: "Mount an external drive read-only under /run/nasty/external; the Files page shows it as @external/<name>.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<
                        nasty_storage::external::ExternalDriveRequest,
                    >(generator)),
                    result: Some(gen_schema::<nasty_storage::external::ExternalDrive>(
                        generator,
                    )),
                },
                Method {
                    name: "device.external.unmount",
                    desc: "Eject an external drive: unmount it so it can be unplugged. Takes the device or the drive's name.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<
                        nasty_storage::external::ExternalDriveRequest,
                    >(generator)),
                    result: None,
                },
                Method {
                    name: "device.set_io_scheduler",
                    desc: "Set and persist the I/O scheduler on the physical whole disk owning a queue, or stop managing it without changing the active scheduler. Device aliases and partitions are resolved through sysfs.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<IoSchedulerUpdate>(generator)),
                    result: Some(gen_schema::<IoSchedulerResult>(generator)),
                },
                Method {
                    name: "device.set_spindown",
                    desc: "Set and persist the idle timeout after which a SATA hard disk spins down, or turn it off. The timer is applied again at every engine start. Setting it wakes the disk if it is asleep.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<SpindownUpdate>(generator)),
                    result: Some(gen_schema::<SpindownResult>(generator)),
                },
            ],
        ),
        (
            "Filesystems",
            vec![
                Method {
                    name: "fs.list",
                    desc: "List all filesystems. Filesystem-scoped sessions see only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<Filesystem>>(generator)),
                },
                Method {
                    name: "fs.unavailable.list",
                    desc: "List UUID-bound host registrations whose filesystem is not currently visible. Filesystem-scoped sessions see only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<UnavailableFilesystem>>(generator)),
                },
                Method {
                    name: "fs.get",
                    desc: "Get a single filesystem by name. Filesystem-scoped sessions may read only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(gen_schema::<Filesystem>(generator)),
                },
                Method {
                    name: "fs.create",
                    desc: "Format and mount a new bcachefs filesystem. Optional prepare_disks requires matching inspected snapshots for selected whole disks; never prepares partitions or unconfirmed devices.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<CreateFilesystemRequest>(generator)),
                    result: Some(gen_schema::<Filesystem>(generator)),
                },
                Method {
                    name: "fs.destroy",
                    desc: "Unmount a filesystem, wipe filesystem signatures/superblocks from its member devices, and unregister it.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<DestroyFilesystemRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "fs.forget",
                    desc: "Forget an unavailable filesystem's host-side registration and operation history without modifying disks or encryption key files.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<ForgetUnavailableRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "fs.mount",
                    desc: "Mount a known filesystem.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(gen_schema::<Filesystem>(generator)),
                },
                Method {
                    name: "fs.unmount",
                    desc: "Unmount a filesystem.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: None,
                },
                Method {
                    name: "fs.options.update",
                    desc: "Update runtime-mutable bcachefs filesystem options (written to sysfs).",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<UpdateFilesystemOptionsRequest>(
                        generator,
                    )),
                    result: Some(gen_schema::<Filesystem>(generator)),
                },
                Method {
                    name: "fs.usage",
                    desc: "Return detailed bcachefs `fs usage` breakdown. Filesystem-scoped sessions may read only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(gen_schema::<FsUsage>(generator)),
                },
                Method {
                    name: "fs.scrub.start",
                    desc: "Start a scrub on a mounted filesystem.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: None,
                },
                Method {
                    name: "fs.scrub.status",
                    desc: "Return current scrub status. Filesystem-scoped sessions may read only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(gen_schema::<ScrubStatus>(generator)),
                },
                Method {
                    name: "fs.scrub.cancel",
                    desc: "Cancel a running scrub by terminating its bcachefs process (#553).",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<ScrubCancelRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "fs.scrub.schedule.get",
                    desc: "Return the optional five-field POSIX scrub schedule and next nominal UTC cron occurrence. Filesystem-scoped sessions may read only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(gen_schema::<ScrubScheduleStatus>(generator)),
                },
                Method {
                    name: "fs.scrub.schedule.update",
                    desc: "Set a filesystem's required, nullable five-field POSIX scrub schedule in UTC, or disable periodic scrubs with null/whitespace. Missed occurrences are not caught up.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<ScrubScheduleUpdate>(generator)),
                    result: Some(gen_schema::<ScrubScheduleStatus>(generator)),
                },
                Method {
                    name: "fs.fsck.start",
                    desc: "Start an offline bcachefs fsck on an unmounted filesystem \
                           (dry run by default; set repair=true to auto-repair).",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: None,
                },
                Method {
                    name: "fs.fsck.status",
                    desc: "Return current fsck status. Filesystem-scoped sessions may read only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(gen_schema::<FsckStatus>(generator)),
                },
                Method {
                    name: "fs.reconcile.status",
                    desc: "Return bcachefs background work (reconcile) status. Filesystem-scoped sessions may read only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(gen_schema::<ReconcileStatus>(generator)),
                },
                Method {
                    name: "bcachefs.usage",
                    desc: "Return raw `bcachefs fs usage` output for a filesystem. Filesystem-scoped sessions may read only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(gen_schema::<FsUsage>(generator)),
                },
                Method {
                    name: "fs.tpm.status",
                    desc: "Report TPM2 host capability and per-filesystem bind state. `tpm_available` reflects whether `/dev/tpmrm0` is present; `bound` reflects whether a sealed-key blob exists for this filesystem. Filesystem-scoped sessions may read only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(gen_schema::<TpmBindStatus>(generator)),
                },
                Method {
                    name: "fs.tpm.bind",
                    desc: "Seal the filesystem's stored encryption key with the host TPM2 (PCR-7 bound). Writes the sealed blob next to the plaintext `.key`; the plaintext is retained as a recovery path until `fs.key.delete` is invoked. Errors when the host has no usable TPM2 or no stored `.key` exists.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(gen_schema::<TpmBindStatus>(generator)),
                },
                Method {
                    name: "fs.tpm.unbind",
                    desc: "Remove the TPM2-sealed copy of the encryption key. The plaintext `.key` is unaffected. No-op success when no sealed blob exists.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(gen_schema::<TpmBindStatus>(generator)),
                },
            ],
        ),
        (
            "Filesystem Devices",
            vec![
                Method {
                    name: "fs.device.add",
                    desc: "Add a device to an existing mounted filesystem.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<DeviceAddRequest>(generator)),
                    result: Some(gen_schema::<Filesystem>(generator)),
                },
                Method {
                    name: "fs.device.remove",
                    desc: "Start removing a device from a filesystem. bcachefs migrates its data off first, which can take hours, so this returns a running job at once; follow it with `fs.device.remove.status`. A refused removal ends in state `refused` with bcachefs's message in `error`. Cancel with `fs.device.evacuate.cancel`.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<DeviceActionRequest>(generator)),
                    result: Some(gen_schema::<nasty_common::jobs::Job>(generator)),
                },
                Method {
                    name: "fs.device.remove.status",
                    desc: "List running and recently finished device removals on a filesystem (the last 20 finished, up to 24 hours; cleared on engine restart). Filesystem-scoped sessions may read only their assigned filesystem.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("filesystem", "Filesystem name.")),
                    result: Some(gen_schema::<Vec<nasty_common::jobs::Job>>(generator)),
                },
                Method {
                    name: "fs.device.evacuate",
                    desc: "Evacuate all data from a device to the remaining filesystem members. Long-running — returns `{\"status\": \"started\"}` immediately. Filesystem events are broadcast every 3s during evacuation.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<DeviceActionRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "fs.device.set_state",
                    desc: "Set persistent device state (`rw`, `ro`, `failed`, `spare`).",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<DeviceSetStateRequest>(generator)),
                    result: Some(gen_schema::<Filesystem>(generator)),
                },
                Method {
                    name: "fs.device.set_label",
                    desc: "Set or update the hierarchical label on a device in a mounted filesystem. Written live via sysfs.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<DeviceSetLabelRequest>(generator)),
                    result: Some(gen_schema::<Filesystem>(generator)),
                },
                Method {
                    name: "fs.device.online",
                    desc: "Bring a device back online.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<DeviceActionRequest>(generator)),
                    result: Some(gen_schema::<Filesystem>(generator)),
                },
                Method {
                    name: "fs.device.offline",
                    desc: "Take a device offline.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<DeviceActionRequest>(generator)),
                    result: Some(gen_schema::<Filesystem>(generator)),
                },
            ],
        ),
        (
            "Subvolumes",
            vec![
                Method {
                    name: "subvolume.list",
                    desc: "List subvolumes in a filesystem.",
                    role: MethodRole::Any,
                    // BUGFIX: docs said "pool" but the runtime parses
                    // "filesystem" (router/subvolume.rs require_str).
                    params: MethodParams::AdHoc(ad_hoc_one("filesystem", "Filesystem name.")),
                    result: Some(gen_schema::<Vec<Subvolume>>(generator)),
                },
                Method {
                    name: "subvolume.list_all",
                    desc: "List all subvolumes across all pools.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<Subvolume>>(generator)),
                },
                Method {
                    name: "subvolume.get",
                    desc: "Get a single subvolume.",
                    role: MethodRole::Any,
                    // BUGFIX: docs said "pool" but the runtime parses "filesystem".
                    params: MethodParams::AdHoc(ad_hoc_two(
                        "filesystem",
                        "Filesystem name.",
                        "name",
                        "Subvolume name.",
                    )),
                    result: Some(gen_schema::<Subvolume>(generator)),
                },
                Method {
                    name: "subvolume.create",
                    desc: "Create a new bcachefs subvolume (filesystem or block-backed).",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CreateSubvolumeRequest>(generator)),
                    result: Some(gen_schema::<Subvolume>(generator)),
                },
                Method {
                    name: "subvolume.create_atomic",
                    desc: "Stage a top-level subvolume privately with initial_properties and publish without replacement only after metadata is complete. Interrupted reservations require explicit recovery.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CreateSubvolumeRequest>(generator)),
                    result: Some(gen_schema::<Subvolume>(generator)),
                },
                Method {
                    name: "subvolume.delete",
                    desc: "Delete a subvolume and all its snapshots.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<DeleteSubvolumeRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "subvolume.attach",
                    desc: "Attach the loop device for a block subvolume (mounts `vol.img` via losetup).",
                    role: MethodRole::Operator,
                    // BUGFIX: docs said "pool" but the runtime parses "filesystem".
                    params: MethodParams::AdHoc(ad_hoc_two(
                        "filesystem",
                        "Filesystem name.",
                        "name",
                        "Subvolume name.",
                    )),
                    result: Some(gen_schema::<Subvolume>(generator)),
                },
                Method {
                    name: "subvolume.detach",
                    desc: "Detach the loop device for a block subvolume.",
                    role: MethodRole::Operator,
                    // BUGFIX: docs said "pool" but the runtime parses "filesystem".
                    params: MethodParams::AdHoc(ad_hoc_two(
                        "filesystem",
                        "Filesystem name.",
                        "name",
                        "Subvolume name.",
                    )),
                    result: Some(gen_schema::<Subvolume>(generator)),
                },
                Method {
                    name: "subvolume.resize",
                    desc: "Resize a block subvolume's backing image.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<ResizeSubvolumeRequest>(generator)),
                    result: Some(gen_schema::<Subvolume>(generator)),
                },
                Method {
                    name: "subvolume.set_properties",
                    desc: "Set arbitrary key-value metadata on a subvolume (stored as POSIX xattrs in the `user.*` namespace). Used by the CSI driver.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<SetPropertiesRequest>(generator)),
                    result: Some(gen_schema::<Subvolume>(generator)),
                },
                Method {
                    name: "subvolume.remove_properties",
                    desc: "Remove specific metadata keys from a subvolume.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<RemovePropertiesRequest>(generator)),
                    result: Some(gen_schema::<Subvolume>(generator)),
                },
                Method {
                    name: "subvolume.find_by_property",
                    desc: "Find subvolumes matching a specific metadata key-value pair.",
                    role: MethodRole::Any,
                    params: MethodParams::Schema(gen_schema::<FindByPropertyRequest>(generator)),
                    result: Some(gen_schema::<Vec<Subvolume>>(generator)),
                },
            ],
        ),
        (
            "Snapshots",
            vec![
                Method {
                    name: "snapshot.list",
                    desc: "List snapshots for all subvolumes in a filesystem.",
                    role: MethodRole::Any,
                    // BUGFIX: docs said "pool" but the runtime parses "filesystem".
                    params: MethodParams::AdHoc(ad_hoc_one("filesystem", "Filesystem name.")),
                    result: Some(gen_schema::<Vec<Snapshot>>(generator)),
                },
                Method {
                    name: "snapshot.create",
                    desc: "Create a snapshot of a subvolume.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CreateSnapshotRequest>(generator)),
                    result: Some(gen_schema::<Snapshot>(generator)),
                },
                Method {
                    name: "snapshot.delete",
                    desc: "Delete a snapshot.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<DeleteSnapshotRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "snapshot.clone",
                    desc: "Clone a snapshot into a new independent subvolume.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CloneSnapshotRequest>(generator)),
                    result: Some(gen_schema::<Subvolume>(generator)),
                },
                Method {
                    name: "snapshot.clone_atomic",
                    desc: "Stage and publish a snapshot clone with replacement initial_properties; never inherit a source volume's user identity properties.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CloneSnapshotRequest>(generator)),
                    result: Some(gen_schema::<Subvolume>(generator)),
                },
                Method {
                    name: "snapshot.rollback",
                    desc: "Roll a subvolume back to a snapshot: quiesce its apps/VMs/shares, take a safety snapshot of the current state, swap the subvolume to the snapshot, and resume. Destructive; filesystem subvolumes only.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<RollbackSnapshotRequest>(generator)),
                    result: Some(gen_schema::<RollbackResult>(generator)),
                },
            ],
        ),
        (
            "NFS Shares",
            vec![
                Method {
                    name: "share.nfs.list",
                    desc: "List NFS shares visible to the current credential scope.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<NfsShare>>(generator)),
                },
                Method {
                    name: "share.nfs.get",
                    desc: "Get an NFS share by ID when it is visible to the current credential scope.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Unique share identifier.")),
                    result: Some(gen_schema::<NfsShare>(generator)),
                },
                Method {
                    name: "share.nfs.create",
                    desc: "Create an NFS share.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CreateNfsShareRequest>(generator)),
                    result: Some(gen_schema::<NfsShare>(generator)),
                },
                Method {
                    name: "share.nfs.update",
                    desc: "Update an NFS share.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<UpdateNfsShareRequest>(generator)),
                    result: Some(gen_schema::<NfsShare>(generator)),
                },
                Method {
                    name: "share.nfs.delete",
                    desc: "Delete an NFS share.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<DeleteNfsShareRequest>(generator)),
                    result: None,
                },
            ],
        ),
        (
            "SMB Shares",
            vec![
                Method {
                    name: "share.smb.list",
                    desc: "List SMB shares visible to the current credential scope.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<SmbShare>>(generator)),
                },
                Method {
                    name: "share.smb.get",
                    desc: "Get an SMB share by ID when it is visible to the current credential scope.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Unique share identifier.")),
                    result: Some(gen_schema::<SmbShare>(generator)),
                },
                Method {
                    name: "share.smb.create",
                    desc: "Create an SMB share.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CreateSmbShareRequest>(generator)),
                    result: Some(gen_schema::<SmbShare>(generator)),
                },
                Method {
                    name: "share.smb.update",
                    desc: "Update an SMB share.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<UpdateSmbShareRequest>(generator)),
                    result: Some(gen_schema::<SmbShare>(generator)),
                },
                Method {
                    name: "share.smb.delete",
                    desc: "Delete an SMB share.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<DeleteSmbShareRequest>(generator)),
                    result: None,
                },
            ],
        ),
        (
            "iSCSI Targets",
            vec![
                Method {
                    name: "share.iscsi.list",
                    desc: "List iSCSI targets whose complete backing storage is visible to the current credential scope.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<IscsiTarget>>(generator)),
                },
                Method {
                    name: "share.iscsi.get",
                    desc: "Get an iSCSI target by ID when all of its backing storage is visible to the current credential scope.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Unique share identifier.")),
                    result: Some(gen_schema::<IscsiTarget>(generator)),
                },
                Method {
                    name: "share.iscsi.create",
                    desc: "Create an iSCSI target. Optionally attach a LUN and ACLs in one call.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CreateTargetRequest>(generator)),
                    result: Some(gen_schema::<IscsiTarget>(generator)),
                },
                Method {
                    name: "share.iscsi.delete",
                    desc: "Delete an iSCSI target.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<DeleteTargetRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "share.iscsi.add_lun",
                    desc: "Add a LUN to an iSCSI target.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<AddLunRequest>(generator)),
                    result: Some(gen_schema::<IscsiTarget>(generator)),
                },
                Method {
                    name: "share.iscsi.remove_lun",
                    desc: "Remove a LUN from an iSCSI target.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<RemoveLunRequest>(generator)),
                    result: Some(gen_schema::<IscsiTarget>(generator)),
                },
                Method {
                    name: "share.iscsi.repair_lun",
                    desc: "Reconnect an unresolved legacy LUN to a managed block subvolume without changing target, portal, or ACL settings.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<RepairLunRequest>(generator)),
                    result: Some(gen_schema::<IscsiTarget>(generator)),
                },
                Method {
                    name: "share.iscsi.add_acl",
                    desc: "Allow an iSCSI initiator IQN to connect.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<AddAclRequest>(generator)),
                    result: Some(gen_schema::<IscsiTarget>(generator)),
                },
                Method {
                    name: "share.iscsi.remove_acl",
                    desc: "Remove an iSCSI initiator ACL.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<RemoveAclRequest>(generator)),
                    result: Some(gen_schema::<IscsiTarget>(generator)),
                },
                Method {
                    name: "share.iscsi.add_portal",
                    desc: "Add a listening portal (IP:port) to an iSCSI target. Use 0.0.0.0 for all IPv4 interfaces, :: for all IPv6 interfaces, or a specific host address.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<AddPortalRequest>(generator)),
                    result: Some(gen_schema::<IscsiTarget>(generator)),
                },
                Method {
                    name: "share.iscsi.remove_portal",
                    desc: "Remove a listening portal from an iSCSI target. The last portal cannot be removed; add a replacement first.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<RemovePortalRequest>(generator)),
                    result: Some(gen_schema::<IscsiTarget>(generator)),
                },
                Method {
                    name: "share.iscsi.set_portals",
                    desc: "Replace an iSCSI target's portal set in one call. The engine orders the transition (adds before removes where possible, conflicting adds after), so swapping the wildcard portal for a specific address on the same port works directly — no temporary portal needed.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<SetPortalsRequest>(generator)),
                    result: Some(gen_schema::<IscsiTarget>(generator)),
                },
            ],
        ),
        (
            "NVMe-oF Subsystems",
            vec![
                Method {
                    name: "share.nvmeof.list",
                    desc: "List NVMe-oF subsystems whose complete backing storage is visible to the current credential scope.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<NvmeofSubsystem>>(generator)),
                },
                Method {
                    name: "share.nvmeof.get",
                    desc: "Get an NVMe-oF subsystem by ID when all of its backing storage is visible to the current credential scope.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Unique share identifier.")),
                    result: Some(gen_schema::<NvmeofSubsystem>(generator)),
                },
                Method {
                    name: "share.nvmeof.create",
                    desc: "Create an NVMe-oF subsystem. Optionally attach a namespace, port, and host ACLs in one call.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CreateSubsystemRequest>(generator)),
                    result: Some(gen_schema::<NvmeofSubsystem>(generator)),
                },
                Method {
                    name: "share.nvmeof.delete",
                    desc: "Delete an NVMe-oF subsystem.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<DeleteSubsystemRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "share.nvmeof.add_namespace",
                    desc: "Add a namespace (block device) to a subsystem.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<AddNamespaceRequest>(generator)),
                    result: Some(gen_schema::<NvmeofSubsystem>(generator)),
                },
                Method {
                    name: "share.nvmeof.remove_namespace",
                    desc: "Remove a namespace from a subsystem.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<RemoveNamespaceRequest>(generator)),
                    result: Some(gen_schema::<NvmeofSubsystem>(generator)),
                },
                Method {
                    name: "share.nvmeof.repair_namespace",
                    desc: "Reconnect an unresolved legacy namespace to a managed block subvolume without changing subsystem, port, or host settings.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<RepairNamespaceRequest>(generator)),
                    result: Some(gen_schema::<NvmeofSubsystem>(generator)),
                },
                Method {
                    name: "share.nvmeof.add_port",
                    desc: "Add a transport port to a subsystem.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<AddPortRequest>(generator)),
                    result: Some(gen_schema::<NvmeofSubsystem>(generator)),
                },
                Method {
                    name: "share.nvmeof.remove_port",
                    desc: "Remove a transport port from a subsystem.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<RemovePortRequest>(generator)),
                    result: Some(gen_schema::<NvmeofSubsystem>(generator)),
                },
                Method {
                    name: "share.nvmeof.add_host",
                    desc: "Allow a host NQN to connect to a subsystem.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<AddHostRequest>(generator)),
                    result: Some(gen_schema::<NvmeofSubsystem>(generator)),
                },
                Method {
                    name: "share.nvmeof.remove_host",
                    desc: "Disallow a host NQN from a subsystem.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<RemoveHostRequest>(generator)),
                    result: Some(gen_schema::<NvmeofSubsystem>(generator)),
                },
            ],
        ),
        (
            "Guest Shares",
            vec![
                Method {
                    name: "guestshare.list",
                    desc: "List all guest file shares (including revoked ones). Never returns plaintext tokens.",
                    role: MethodRole::Operator,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<GuestShareInfo>>(generator)),
                },
                Method {
                    name: "guestshare.get",
                    desc: "Fetch a single guest share by id.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Share id (UUID).")),
                    result: Some(gen_schema::<GuestShareInfo>(generator)),
                },
                Method {
                    name: "guestshare.create",
                    desc: "Create a guest share for one or more paths under /fs. Returns the plaintext URL token exactly once — only its hash is stored.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CreateGuestShareRequest>(generator)),
                    result: Some(gen_schema::<CreateGuestShareResult>(generator)),
                },
                Method {
                    name: "guestshare.revoke",
                    desc: "Revoke a guest share. The record is kept (marked revoked) so history survives.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Share id (UUID) to revoke.")),
                    result: Some(gen_schema::<GuestShareInfo>(generator)),
                },
                Method {
                    name: "guestshare.remove",
                    desc: "Remove a *revoked* guest share from the management list. The record is kept on disk (hidden) for audit/history; revoke the share first.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "id",
                        "Share id (UUID) to remove. Must already be revoked.",
                    )),
                    result: None,
                },
            ],
        ),
        // ── Authentication adjuncts ────────────────────────────────────
        (
            "OIDC",
            vec![
                Method {
                    name: "auth.oidc.config_status",
                    desc: "Return the current OIDC settings with `client_secret` redacted to `<set>`/`<unset>` so the secret value never leaves the engine.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<OidcSettings>(generator)),
                },
                Method {
                    name: "auth.oidc.test",
                    desc: "Dry run that maps a sample claims object through the current OIDC role-mapping policy without contacting the IdP.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<OidcTestClaims>(generator)),
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "role": {"type": ["string", "null"], "description": "Matched role name, or null when no mapping fires."}
                        },
                        "required": ["role"]
                    })),
                },
                Method {
                    name: "auth.oidc.update_config",
                    desc: "Update the OIDC settings (preserves the stored client_secret if the caller sends the `<unchanged>` placeholder), rebuild the live OIDC client, and audit-log the change.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<OidcSettings>(generator)),
                    result: Some(gen_schema::<OidcSettings>(generator)),
                },
            ],
        ),
        (
            "WebAuthn",
            vec![
                Method {
                    name: "auth.webauthn.config",
                    desc: "Return the engine-pinned WebAuthn RP ID so the WebUI can pre-check the operator's current origin before triggering credential creation.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "rp_id": {"type": "string", "description": "RP ID baked into this engine instance."}
                        },
                        "required": ["rp_id"]
                    })),
                },
                Method {
                    name: "auth.webauthn.list",
                    desc: "List the calling user's registered WebAuthn credentials (label, created_at, base64url credential_id) — no public-key material.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(serde_json::json!({
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": {"type": "string"},
                                "created_at": {"type": "integer", "minimum": 0},
                                "credential_id": {"type": "string", "description": "Base64url credential ID, stable across listings."}
                            },
                            "required": ["label", "created_at", "credential_id"]
                        }
                    })),
                },
                Method {
                    name: "auth.webauthn.register.start",
                    desc: "Begin WebAuthn registration: issue a server-side challenge and return creation_options for `navigator.credentials.create` plus a registration_id to round-trip to `register.finish`; rejects when the user has no non-WebAuthn fallback factor.",
                    role: MethodRole::Any,
                    params: MethodParams::Schema(gen_schema::<WebauthnRegisterStartRequest>(
                        generator,
                    )),
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "registration_id": {"type": "string", "description": "Opaque token to pass back to register.finish."},
                            "creation_options": {"type": "object", "description": "Browser-facing `PublicKeyCredentialCreationOptions`; pass straight to `navigator.credentials.create`."}
                        },
                        "required": ["registration_id", "creation_options"]
                    })),
                },
                Method {
                    name: "auth.webauthn.register.finish",
                    desc: "Complete WebAuthn registration: validate the browser's `navigator.credentials.create` response against the pending challenge and persist the new passkey under the caller's user record.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "registration_id": {"type": "string", "description": "Opaque token from register.start."},
                            "response": {"type": "object", "description": "Browser's `RegisterPublicKeyCredential` response object."}
                        },
                        "required": ["registration_id", "response"]
                    })),
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "label": {"type": "string"},
                            "created_at": {"type": "integer", "minimum": 0},
                            "credential_id": {"type": "string"}
                        },
                        "required": ["label", "created_at", "credential_id"]
                    })),
                },
                Method {
                    name: "auth.webauthn.delete",
                    desc: "Delete one of the calling user's own registered WebAuthn credentials, identified by its base64url credential_id.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "credential_id",
                        "Base64url credential ID to remove.",
                    )),
                    result: None,
                },
                Method {
                    name: "auth.webauthn.reset_for_user",
                    desc: "Admin recovery: clear every WebAuthn credential registered to the target user (used when they've lost all authenticators); audit-logged.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "username",
                        "Login username whose credentials should be cleared.",
                    )),
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "removed": {"type": "integer", "minimum": 0, "description": "Number of credentials cleared (0 is a successful no-op)."}
                        },
                        "required": ["removed"]
                    })),
                },
            ],
        ),
        // ── Audit log ────────────────────────────────────────────────────
        (
            "Audit",
            vec![
                Method {
                    name: "audit.list",
                    desc: "Return the most recent global audit-log entries (default 200, capped by `limit`), parsed line-by-line in reverse chronological order. Requires an unscoped Admin because records include other users' identities, client addresses, denied operations, and mutation details.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "limit": {"type": "integer", "minimum": 0, "default": 200, "description": "Maximum number of entries to return."}
                        }
                    })),
                    result: Some(serde_json::json!({
                        "type": "array",
                        "items": {"type": "object", "description": "Parsed JSON line from the audit log — schema varies by event."}
                    })),
                },
                Method {
                    name: "audit.mine",
                    desc: "Return only the current authenticated user's recent structured audit entries, filtered server-side before the bounded limit is applied.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "limit": {"type": "integer", "minimum": 0, "maximum": 500, "default": 200}
                        }
                    })),
                    result: Some(serde_json::json!({
                        "type": "array",
                        "items": {"type": "object"}
                    })),
                },
            ],
        ),
        // ── System (additions to the existing System group) ─────────────
        (
            "System (continued)",
            vec![Method {
                name: "system.reboot_required",
                desc: "Return true if the booted kernel/modules differ from the current system (a reboot is needed).",
                role: MethodRole::Any,
                params: MethodParams::None,
                result: Some(serde_json::json!({"type": "boolean"})),
            }],
        ),
        // ── System: NixOS generations ────────────────────────────────────
        (
            "System Generations",
            vec![
                Method {
                    name: "system.generations.list",
                    desc: "List all NixOS generations with metadata (date, kernel, NASty version, current/booted flags, user-assigned label).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<Generation>>(generator)),
                },
                Method {
                    name: "system.generations.label",
                    desc: "Set or clear a user-assigned label (e.g. \"known good\") on a NixOS generation.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "generation": {"type": "integer", "minimum": 0, "description": "Generation number to label."},
                            "label": {"type": ["string", "null"], "description": "New label, or null to clear."}
                        },
                        "required": ["generation"]
                    })),
                    result: None,
                },
                Method {
                    name: "system.generations.delete",
                    desc: "Delete a specific NixOS generation from the boot menu.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "generation": {"type": "integer", "minimum": 0, "description": "Generation number to delete."}
                        },
                        "required": ["generation"]
                    })),
                    result: None,
                },
                Method {
                    name: "system.generations.switch",
                    desc: "Switch the active system to a specific NixOS generation (rebuild-switch into it). Returns immediately while the switch runs in the background.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "generation": {"type": "integer", "minimum": 0, "description": "Generation number to switch to."}
                        },
                        "required": ["generation"]
                    })),
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "status": {"type": "string", "enum": ["started"]}
                        },
                        "required": ["status"]
                    })),
                },
            ],
        ),
        // ── System: Hardware introspection ───────────────────────────────
        (
            "System Hardware",
            vec![
                Method {
                    name: "system.hardware.iommu",
                    desc: "Return IOMMU groups with their PCI device members (for passthrough planning).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<IommuGroup>>(generator)),
                },
                Method {
                    name: "system.hardware.summary",
                    desc: "Return a host hardware summary (DMI system/BIOS, CPU, memory DIMMs, USB devices, TPM, Secure Boot state).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<HardwareSummary>(generator)),
                },
            ],
        ),
        // ── System: Logs (journal + tracing filter) ──────────────────────
        (
            "System Logs",
            vec![
                Method {
                    name: "system.logs",
                    desc: "Return the tail of a systemd unit's journal. Requires an unscoped Admin session because journal entries can contain sensitive system data.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "unit": {"type": "string", "default": "nasty-engine", "description": "Systemd unit to read."},
                            "lines": {"type": "integer", "minimum": 0, "default": 100, "description": "Number of lines from the tail."},
                            "grep": {"type": "string", "description": "Optional substring filter."}
                        }
                    })),
                    result: Some(
                        serde_json::json!({"type": "string", "description": "Raw `journalctl` stdout."}),
                    ),
                },
                Method {
                    name: "system.logs.units",
                    desc: "Return the list of well-known systemd units that exist on this host (for the log-viewer unit picker).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(serde_json::json!({
                        "type": "array",
                        "items": {"type": "string"}
                    })),
                },
                Method {
                    name: "system.log.level",
                    desc: "Return the engine's currently-active tracing/log filter string.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(
                        serde_json::json!({"type": "string", "description": "Rendered `EnvFilter` directive."}),
                    ),
                },
                Method {
                    name: "system.log.set_level",
                    desc: "Hot-reload the engine's tracing log filter without restart.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "filter",
                        "New `EnvFilter` directive (e.g. `nasty_engine=trace,nasty_storage=debug`).",
                    )),
                    result: None,
                },
            ],
        ),
        // ── System: Metrics proxy ────────────────────────────────────────
        (
            "System Metrics",
            vec![
                Method {
                    name: "system.metrics.history",
                    desc: "Proxy historical metrics samples (CPU/net/disk/etc.) from the nasty-metrics sidecar.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "kind": {"type": "string", "description": "Resource kind (cpu, net, disk, ...)."},
                            "name": {"type": "string", "description": "Resource name (interface, device, ...)."},
                            "range": {"type": "string", "description": "Lookback window (e.g. `1h`, `24h`)."},
                            "offset": {"type": "integer", "description": "Seconds offset from now (negative = past)."}
                        }
                    })),
                    result: Some(serde_json::json!({
                        "type": "array",
                        "items": {"type": "object", "description": "Time-series window — see ResourceHistory for shape."}
                    })),
                },
                Method {
                    name: "system.metrics.prometheus",
                    desc: "Proxy the raw Prometheus-formatted scrape from the nasty-metrics sidecar.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(
                        serde_json::json!({"type": "string", "description": "Prometheus exposition text."}),
                    ),
                },
            ],
        ),
        // ── System: ACME (TLS automation) ────────────────────────────────
        (
            "System ACME",
            vec![
                Method {
                    name: "system.acme.status",
                    desc: "Return the current ACME certificate issuance status (state, message, domain, issuer, expiry).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<AcmeStatus>(generator)),
                },
                Method {
                    name: "system.acme.reset",
                    desc: "Reset the in-memory ACME certificate issuance status back to \"idle\".",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: None,
                },
                Method {
                    name: "system.acme.retry",
                    desc: "Re-apply Caddy's TLS automation policy from disk to retry stalled ACME issuance.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: None,
                },
            ],
        ),
        // ── System: TLS introspection ────────────────────────────────────
        (
            "System TLS",
            vec![
                Method {
                    name: "system.tls.host_statuses",
                    desc: "Return per-host TLS automation status for every hostname Caddy is managing (active/issuing/failed/pending with last log message).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<HostTlsStatus>>(generator)),
                },
                Method {
                    name: "system.tls.local_ca_root",
                    desc: "Return Caddy's internal-CA root certificate (PEM) so operators can import it into their trust store. Errors with a \"try again\" message when Caddy hasn't bootstrapped yet.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(
                        serde_json::json!({"type": "string", "description": "PEM-encoded root certificate."}),
                    ),
                },
            ],
        ),
        // ── System: NUT (UPS) ────────────────────────────────────────────
        (
            "System NUT (UPS)",
            vec![
                Method {
                    name: "system.nut.config.get",
                    desc: "Return the persisted NUT (UPS) configuration.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<NutConfig>(generator)),
                },
                Method {
                    name: "system.nut.config.update",
                    desc: "Apply a partial update to the NUT configuration and persist it.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<NutConfigUpdate>(generator)),
                    result: Some(gen_schema::<NutConfig>(generator)),
                },
                Method {
                    name: "system.nut.apply_status",
                    desc: "Return the outcome of the most recent NUT configuration apply.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<NutApplyStatus>(generator)),
                },
                Method {
                    name: "system.nut.status",
                    desc: "Return the live UPS status (charge, runtime, voltage, load, model) as reported by `upsc`.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<UpsStatus>(generator)),
                },
            ],
        ),
        // ── System: watchdog ─────────────────────────────────────────────
        (
            "System Watchdog",
            vec![
                Method {
                    name: "system.watchdog.config.get",
                    desc: "Return the persisted load, memory, and IPv4 ping watchdog configuration.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<WatchdogConfig>(generator)),
                },
                Method {
                    name: "system.watchdog.config.update",
                    desc: "Validate and apply a partial watchdog configuration update. Active checks can reboot the appliance when their failure persists.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<WatchdogConfigUpdate>(generator)),
                    result: Some(gen_schema::<WatchdogConfig>(generator)),
                },
            ],
        ),
        // ── System: RDMA transports ──────────────────────────────────────
        (
            "System RDMA",
            vec![
                Method {
                    name: "system.rdma.status",
                    desc: "Return RDMA capability and opt-in state: detected RDMA devices (InfiniBand/RoCE), transport-module availability, and whether nfsd has an RDMA listener.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<RdmaStatus>(generator)),
                },
                Method {
                    name: "system.rdma.set",
                    desc: "Enable or disable RDMA share transports on this box (per-box opt-in; enabling requires an RDMA-capable device, disabling requires no remaining RDMA ports/portals).",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<RdmaSetRequest>(generator)),
                    result: Some(gen_schema::<RdmaStatus>(generator)),
                },
            ],
        ),
        // ── System: PCI passthrough ──────────────────────────────────────
        (
            "System Passthrough",
            vec![
                Method {
                    name: "system.passthrough.get",
                    desc: "Return the persisted PCI vfio-pci passthrough configuration (per-device BDF claims applied at boot).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<PassthroughConfig>(generator)),
                },
                Method {
                    name: "system.passthrough.update",
                    desc: "Validate, persist, and regenerate the passthrough Nix snippet from a new per-device address list (reboot required to apply).",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<PassthroughUpdate>(generator)),
                    result: Some(gen_schema::<PassthroughConfig>(generator)),
                },
            ],
        ),
        // ── System: VM guest tools ───────────────────────────────────────
        (
            "System Guest Tools",
            vec![
                Method {
                    name: "system.guest_tools.status",
                    desc: "Return VM guest-tools state: opt-in flag, detected hypervisor, and the live rebuild state.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<GuestToolsStatus>(generator)),
                },
                Method {
                    name: "system.guest_tools.set",
                    desc: "Enable/disable the per-box VM guest integrations (VMware open-vm-tools / Hyper-V), regenerate the Nix overlay, and trigger nixos-rebuild switch to apply without a reboot.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<GuestToolsUpdate>(generator)),
                    result: Some(gen_schema::<GuestToolsStatus>(generator)),
                },
            ],
        ),
        // ── System: Secure Boot ──────────────────────────────────────────
        (
            "System Secure Boot",
            vec![
                Method {
                    name: "system.secure_boot.readiness",
                    desc: "Compute the Secure Boot readiness checklist (UEFI/TPM/ESP space/lanzaboote-in-flake/sbctl keys) for the Hardware page.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<ReadinessReport>(generator)),
                },
                Method {
                    name: "system.secure_boot.enrollment.status",
                    desc: "Return the combined persistent enrollment state plus the live `nasty-rebuild` unit snapshot.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<EnrollmentStatusResponse>(generator)),
                },
                Method {
                    name: "system.secure_boot.enrollment.begin",
                    desc: "Start the Secure Boot enrollment ceremony by writing the lanzaboote Nix overlay and locking inputs.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(gen_schema::<EnrollmentState>(generator)),
                },
                Method {
                    name: "system.secure_boot.enrollment.rebuild",
                    desc: "Trigger `nasty-rebuild` via systemd-run to apply the enrollment overlay the wizard wrote.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "triggered": {"type": "boolean", "enum": [true]}
                        },
                        "required": ["triggered"]
                    })),
                },
                Method {
                    name: "system.secure_boot.enrollment.complete",
                    desc: "Mark the Secure Boot enrollment ceremony done (only valid from PostEnrollment phase).",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(gen_schema::<EnrollmentState>(generator)),
                },
                Method {
                    name: "system.secure_boot.enrollment.abort",
                    desc: "Abort an in-progress Secure Boot enrollment by removing the lanzaboote overlay and lock entries.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "reason": {"type": "string", "description": "Optional operator-supplied reason recorded in audit log."}
                        }
                    })),
                    result: Some(gen_schema::<EnrollmentState>(generator)),
                },
            ],
        ),
        // ── System: SSH ──────────────────────────────────────────────────
        (
            "System SSH",
            vec![
                Method {
                    name: "system.ssh.status",
                    desc: "Return whether sshd password auth is enabled and the list of authorized SSH keys.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "password_auth": {"type": "boolean"},
                            "keys": {"type": "array", "items": {"type": "string"}}
                        },
                        "required": ["password_auth", "keys"]
                    })),
                },
                Method {
                    name: "system.ssh.add_key",
                    desc: "Append an SSH public key to `/root/.ssh/authorized_keys`.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "key",
                        "One OpenSSH public key line with an optional comment, validated by ssh-keygen.",
                    )),
                    result: None,
                },
                Method {
                    name: "system.ssh.remove_key",
                    desc: "Remove a matching SSH public key line from `/root/.ssh/authorized_keys`.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "key",
                        "Full public key line to remove.",
                    )),
                    result: None,
                },
                Method {
                    name: "system.ssh.set_password_auth",
                    desc: "Toggle sshd `PasswordAuthentication` via the engine-managed override file and reload sshd. Refuses to disable when no SSH keys are present.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "enabled": {"type": "boolean", "default": true, "description": "True to enable password auth, false to disable."}
                        }
                    })),
                    result: None,
                },
            ],
        ),
        // ── System: Tailscale ────────────────────────────────────────────
        (
            "System Tailscale",
            vec![
                Method {
                    name: "system.tailscale.get",
                    desc: "Return the persisted Tailscale config plus the live daemon/connection state (IP, hostname, version).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<TailscaleStatus>(generator)),
                },
                Method {
                    name: "system.tailscale.connect",
                    desc: "Start the Tailscale daemon and authenticate with the supplied auth key (falling back to the stored key when empty); also re-sync NVMe-oF ports for the new Tailscale IP.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<TailscaleConnectRequest>(generator)),
                    result: Some(gen_schema::<TailscaleStatus>(generator)),
                },
                Method {
                    name: "system.tailscale.set_accept_routes",
                    desc: "Set whether the NAS accepts advertised tailnet routes. Defaults to false to preserve local LAN connectivity.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<TailscaleRoutesRequest>(generator)),
                    result: Some(gen_schema::<TailscaleStatus>(generator)),
                },
                Method {
                    name: "system.tailscale.disconnect",
                    desc: "Stop the Tailscale daemon, persist `enabled=false`, and clean up NVMe-oF ports on the 100.x Tailscale IP.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(gen_schema::<TailscaleStatus>(generator)),
                },
            ],
        ),
        // ── System: Tuning ───────────────────────────────────────────────
        (
            "System Tuning",
            vec![
                Method {
                    name: "system.tuning.get",
                    desc: "Return the persisted system-wide NAS performance tuning configuration (NFS/SMB/iSCSI/VM-writeback knobs).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<TuningConfig>(generator)),
                },
                Method {
                    name: "system.tuning.update",
                    desc: "Apply a partial update to the tuning configuration, persist it, and reapply the affected sysctl/Samba/etc. settings.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<TuningUpdate>(generator)),
                    result: Some(gen_schema::<TuningConfig>(generator)),
                },
            ],
        ),
        // ── System: Firewall ─────────────────────────────────────────────
        (
            "System Firewall",
            vec![
                Method {
                    name: "system.firewall.status",
                    desc: "Return the current firewall rules, per-service source/interface restrictions, and Docker-managed app ports allowed by the forward policy.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<FirewallStatus>(generator)),
                },
                Method {
                    name: "system.firewall.restrict",
                    desc: "Set per-service source-IP/interface restrictions and rebuild the nftables rules.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "service": {"type": "string", "description": "Service name (nfs, smb, iscsi, …)."},
                            "sources": {"type": "array", "items": {"type": "string"}, "description": "Allowed source CIDRs. Omit to clear."},
                            "interfaces": {"type": "array", "items": {"type": "string"}, "description": "Allowed interfaces. Omit to clear."}
                        },
                        "required": ["service"]
                    })),
                    result: None,
                },
                Method {
                    name: "system.firewall.custom.add",
                    desc: "Open a user-managed TCP/UDP port or contiguous range on the host firewall (issue #620). Rejects ports a NASty service owns; returns { rule, warnings } where warnings flag overlap with a Docker-published port (allowed but redundant).",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<
                        nasty_system::firewall::CustomRuleInput,
                    >(generator)),
                    result: None,
                },
                Method {
                    name: "system.firewall.custom.update",
                    desc: "Update a custom firewall port rule by id (full replace of its fields, including the enable/disable toggle). Same validation and { rule, warnings } response as add.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "required": ["id", "label", "transport", "from", "to", "enabled"],
                        "properties": {
                            "id": { "type": "string", "description": "Custom rule id." },
                            "label": { "type": "string", "description": "Required human label." },
                            "transport": { "type": "string", "enum": ["tcp", "udp"] },
                            "from": { "type": "integer", "description": "Low port (1–65535)." },
                            "to": { "type": "integer", "description": "High port; equals from for a single port." },
                            "source": { "type": "string", "description": "Optional source IP/CIDR." },
                            "iface": { "type": "string", "description": "Optional interface name." },
                            "enabled": { "type": "boolean", "description": "Whether the rule is rendered into nft." }
                        }
                    })),
                    result: None,
                },
                Method {
                    name: "system.firewall.custom.remove",
                    desc: "Remove a user-managed custom firewall port rule by id and rebuild the nftables ruleset.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Custom rule id.")),
                    result: None,
                },
            ],
        ),
        // ── System Update (release channel) ──────────────────────────────
        (
            "System Update Channel",
            vec![
                Method {
                    name: "system.update.channel.get",
                    desc: "Return the currently-selected release channel (Mild/Spicy/Nasty).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<ReleaseChannel>(generator)),
                },
                Method {
                    name: "system.update.channel.set",
                    desc: "Persist the selected release channel.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "channel",
                        "Channel name (`mild`, `spicy`, or `nasty`).",
                    )),
                    result: Some(gen_schema::<ReleaseChannel>(generator)),
                },
            ],
        ),
        // ── Network (NetworkManager + pending-txn flow) ──────────────────
        (
            "Network (continued)",
            vec![
                Method {
                    name: "system.network.pending",
                    desc: "Return the list of network-update transactions still awaiting confirm-or-rollback.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<NetworkPendingTxn>>(generator)),
                },
                Method {
                    name: "system.network.confirm",
                    desc: "Confirm a pending network-change rollback transaction so the new config sticks.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<ConfirmRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "system.network.nm_preview",
                    desc: "Compute the diff between desired NetworkManager profiles and NM's current state without applying or persisting changes.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<NmDiff>(generator)),
                },
                Method {
                    name: "system.network.nm_apply",
                    desc: "Apply the desired NetworkManager profile set (add/update/delete + activate) to the live system.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(gen_schema::<NmApplyOutcome>(generator)),
                },
            ],
        ),
        // ── Protocols & Services (continued) ─────────────────────────────
        (
            "Protocols & Services (continued)",
            vec![
                Method {
                    name: "service.base_names.get",
                    desc: "Return the configured iSCSI IQN prefix and NVMe-oF NQN prefix used as the base for newly created targets/subsystems (built-in defaults if no override file exists).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "iqn_prefix": {"type": "string"},
                            "nqn_prefix": {"type": "string"}
                        },
                        "required": ["iqn_prefix", "nqn_prefix"]
                    })),
                },
                Method {
                    name: "service.base_names.update",
                    desc: "Persist user-supplied iSCSI IQN and/or NVMe-oF NQN base name prefixes so future target/subsystem creations use them.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "iqn_prefix": {"type": "string"},
                            "nqn_prefix": {"type": "string"}
                        }
                    })),
                    result: None,
                },
                Method {
                    name: "service.rest_server.config",
                    desc: "Return the configured filesystem path used by the embedded `nasty-rest-server` (restic REST API) backup endpoint.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {"path": {"type": "string"}},
                        "required": ["path"]
                    })),
                },
                Method {
                    name: "service.rest_server.configure",
                    desc: "Set the rest-server storage path, auto-creating a subvolume under `/fs/<name>/...` if needed, persisting the path, and restarting `nasty-rest-server` to pick up the change.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "path",
                        "Absolute filesystem path for restic REST API storage.",
                    )),
                    result: None,
                },
                Method {
                    name: "service.rest_server.credentials",
                    desc: "Return the basic-auth username + password the rest-server requires. Source-side backup profiles need these in their target URL as `https://<user>:<password>@<host>:8000/`. Credentials are generated lazily on first call and persisted (password sealed via systemd-creds). Operators who lose track can re-read this RPC at any time.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(
                        gen_schema::<nasty_system::rest_server::RestServerCredentials>(generator),
                    ),
                },
                Method {
                    name: "service.rest_server.rotate_credentials",
                    desc: "Generate a fresh random password (and optionally a new username), rewrite the htpasswd file, restart `nasty-rest-server` so it picks up the new file. Source-side backup profiles pointing at this rest-server need their URLs updated with the new credentials before the next run, or they'll fail with HTTP 401.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "username": {
                                "type": "string",
                                "description": "Optional new username. Omit or pass empty to keep the existing one."
                            }
                        }
                    })),
                    result: Some(
                        gen_schema::<nasty_system::rest_server::RestServerCredentials>(generator),
                    ),
                },
            ],
        ),
        // ── Telemetry ────────────────────────────────────────────────────
        (
            "Telemetry",
            vec![Method {
                name: "telemetry.send",
                desc: "Trigger an immediate usage telemetry report (random installation ID; mounted drive, capacity, and used-space totals; VM/app and configured sharing export counts; version/build; architecture). No-op when telemetry is disabled in settings.",
                role: MethodRole::Admin,
                params: MethodParams::None,
                result: Some(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "sent": {"type": "boolean", "description": "True if the report was transmitted; false when telemetry is disabled."}
                    },
                    "required": ["sent"]
                })),
            }],
        ),
        // ── Notifications ────────────────────────────────────────────────
        (
            "Notifications",
            vec![
                Method {
                    name: "notifications.config.get",
                    desc: "Return the persisted notification-channels configuration (SMTP / Telegram / Webhook / ntfy / Signal), with dedicated secret fields redacted. Requires an unscoped Admin because endpoint URLs and arbitrary headers can contain credentials.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(gen_schema::<NotificationConfig>(generator)),
                },
                Method {
                    name: "notifications.config.update",
                    desc: "Replace the on-disk notifications config with the supplied one. Requires an unscoped Admin. File is chmod 0600 because it carries SMTP passwords and bot tokens.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<NotificationConfig>(generator)),
                    result: None,
                },
                Method {
                    name: "notifications.test",
                    desc: "Send a one-shot test message (\"NASty Test\") through the supplied channel configuration without persisting it. Requires an unscoped Admin.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<ChannelType>(generator)),
                    result: Some(
                        serde_json::json!({"type": "string", "description": "Human-readable confirmation."}),
                    ),
                },
                Method {
                    name: "notifications.test_saved",
                    desc: "Send a test message through an already-saved channel, identified by id. Requires an unscoped Admin. Sealed secrets are resolved server-side, so the secret never has to round-trip through the client.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(serde_json::json!({
                        "type": "object",
                        "required": ["id"],
                        "properties": {
                            "id": {"type": "string", "description": "Channel id from notifications.config.get."}
                        }
                    })),
                    result: Some(
                        serde_json::json!({"type": "string", "description": "Human-readable confirmation."}),
                    ),
                },
            ],
        ),
        // ── Firmware (fwupd) ─────────────────────────────────────────────
        (
            "Firmware",
            vec![
                Method {
                    name: "firmware.available",
                    desc: "Report whether firmware management is usable on this host (false inside VMs as detected by `systemd-detect-virt`, true on bare metal).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(serde_json::json!({"type": "boolean"})),
                },
                Method {
                    name: "firmware.devices",
                    desc: "List every device known to `fwupdmgr` with its name, vendor, device ID, and currently installed firmware version (no update check).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<FirmwareDevice>>(generator)),
                },
                Method {
                    name: "firmware.check",
                    desc: "Refresh host-wide LVFS metadata via `fwupdmgr refresh` then return pending firmware updates. Requires an unscoped Admin session.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<FirmwareDevice>>(generator)),
                },
                Method {
                    name: "firmware.constraints",
                    desc: "Return a snapshot of system-level blockers on applying firmware updates (today: whether Secure Boot enforcement is preventing fwupd's capsule shim per lanzaboote#591).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<FirmwareConstraints>(generator)),
                },
                Method {
                    name: "firmware.update",
                    desc: "Apply the available firmware update for the named device via fwupd. Requires an unscoped Admin session and refuses the call if Secure Boot constraints block the capsule-apply path.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "device_id",
                        "fwupd device identifier (from firmware.devices).",
                    )),
                    result: Some(gen_schema::<FirmwareUpdateResult>(generator)),
                },
            ],
        ),
        // ── Filesystem additions (key/lock/reconcile/dependents) ─────────
        (
            "Filesystem Encryption",
            vec![
                Method {
                    name: "fs.lock",
                    desc: "Lock an encrypted filesystem by unmounting it (with cascading dependent teardown) and unlinking its key from the session keyring.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(gen_schema::<Filesystem>(generator)),
                },
                Method {
                    name: "fs.unlock",
                    desc: "Unlock an encrypted filesystem by passing the supplied passphrase to `bcachefs unlock` against its first device, loading the key into the session keyring.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_two(
                        "name",
                        "Filesystem name.",
                        "passphrase",
                        "User-supplied unlock passphrase.",
                    )),
                    result: Some(gen_schema::<Filesystem>(generator)),
                },
                Method {
                    name: "fs.key.export",
                    desc: "Read and return the stored encryption key file contents for the named encrypted filesystem.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(
                        serde_json::json!({"type": "string", "description": "Raw key file contents."}),
                    ),
                },
                Method {
                    name: "fs.key.delete",
                    desc: "Delete the on-disk stored encryption key for an encrypted filesystem, switching it to passphrase-only mode.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: None,
                },
            ],
        ),
        (
            "Filesystem Reconcile",
            vec![
                Method {
                    name: "fs.reconcile.enable",
                    desc: "Turn on bcachefs background reconcile work on a mounted filesystem by writing `1` to its sysfs `reconcile_enabled` knob.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: None,
                },
                Method {
                    name: "fs.reconcile.disable",
                    desc: "Turn off bcachefs background reconcile work on a mounted filesystem by writing `0` to its sysfs `reconcile_enabled` knob.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: None,
                },
                Method {
                    name: "fs.copygc.enable",
                    desc: "Resume bcachefs copy garbage collection on a mounted filesystem by writing `1` to its sysfs `copygc_enabled` knob (#553).",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: None,
                },
                Method {
                    name: "fs.copygc.disable",
                    desc: "Pause bcachefs copy garbage collection on a mounted filesystem by writing `0` to its sysfs `copygc_enabled` knob — the same lever nasty-top's advisor pulls on write-stalls (#553).",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: None,
                },
                Method {
                    name: "fs.device.evacuate.cancel",
                    desc: "Cancel a running device evacuation: terminate the bcachefs process and return the device to read-write. Migrated data stays migrated (#553).",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<DeviceActionRequest>(generator)),
                    result: None,
                },
            ],
        ),
        (
            "Filesystem Dependents",
            vec![
                Method {
                    name: "fs.dependents",
                    desc: "Return all downstream entities (subvolumes, apps, VMs, backup jobs, NFS/SMB/iSCSI/NVMe-oF shares) that reference a given filesystem, used to preview impact before destructive operations like lock. Filesystem-scoped sessions may read only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(gen_schema::<FsDependents>(generator)),
                },
                Method {
                    name: "fs.locked_dependents",
                    desc: "Return the reverse-index of currently locked encrypted filesystems mapped to their app/VM dependents (for the WebUI's \"locked on FS\" badges). Filesystem-scoped sessions see only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<FsDependents>>(generator)),
                },
            ],
        ),
        // ── bcachefs tools (additions) ───────────────────────────────────
        (
            "bcachefs Tools",
            vec![
                Method {
                    name: "bcachefs.top",
                    desc: "Capture ~2 seconds of `bcachefs fs top` output for the named filesystem via a PTY, strip ANSI/header noise, and return the last complete frame as plain text. Filesystem-scoped sessions may read only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(
                        serde_json::json!({"type": "string", "description": "Cleaned plain-text frame."}),
                    ),
                },
                Method {
                    name: "bcachefs.timestats",
                    desc: "Run `bcachefs fs timestats --json --once` against the named filesystem's mount point and return the parsed JSON (latency/duration histograms for bcachefs operations). Filesystem-scoped sessions may read only their assigned filesystem; owner-scoped sessions are denied.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Filesystem name.")),
                    result: Some(
                        serde_json::json!({"type": "object", "description": "Raw `bcachefs fs timestats --json` output — schema follows upstream bcachefs."}),
                    ),
                },
            ],
        ),
        // ── Subvolume additions ──────────────────────────────────────────
        (
            "Subvolumes (continued)",
            vec![
                Method {
                    name: "subvolume.children",
                    desc: "List nested child subvolume names found beneath the named parent subvolume on the given filesystem, filtered by the session's filesystem and owner scopes.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_two(
                        "filesystem",
                        "Filesystem name.",
                        "name",
                        "Parent subvolume name.",
                    )),
                    result: Some(serde_json::json!({
                        "type": "array",
                        "items": {"type": "string", "description": "Child subvolume name."}
                    })),
                },
                Method {
                    name: "subvolume.clone",
                    desc: "Create a writable COW clone of a subvolume by taking a non-read-only bcachefs snapshot under a new name (O(1), shares data blocks with the source).",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CloneSubvolumeRequest>(generator)),
                    result: Some(gen_schema::<Subvolume>(generator)),
                },
                Method {
                    name: "subvolume.clone_atomic",
                    desc: "Stage and publish a subvolume clone with replacement initial_properties. Interrupted reservations are preserved for explicit recovery.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CloneSubvolumeRequest>(generator)),
                    result: Some(gen_schema::<Subvolume>(generator)),
                },
                Method {
                    name: "subvolume.update",
                    desc: "Update mutable subvolume attributes (compression, comments, foreground/background/promote/metadata targets, data replicas, erasure coding) via bcachefs `set-file-option` and xattrs.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<UpdateSubvolumeRequest>(generator)),
                    result: Some(gen_schema::<Subvolume>(generator)),
                },
                Method {
                    name: "subvolume.list_dependents",
                    desc: "Batched read returning the set of downstream entities (apps, VMs, backup jobs, shares of every protocol) attributed to each subvolume visible under the session's filesystem and owner scopes.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<SubvolumeDependents>>(generator)),
                },
            ],
        ),
        // ── SMB users ────────────────────────────────────────────────────
        (
            "SMB Users",
            vec![
                Method {
                    name: "smb.user.list",
                    desc: "List SMB users by parsing `pdbedit -L` output and filtering to UIDs ≥ 3000.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<SmbUser>>(generator)),
                },
                Method {
                    name: "smb.user.create",
                    desc: "Create a Linux system user (no shell, no home, UID auto-assigned from 3000+) and set their Samba password. Requires the SMB protocol and an unscoped Operator or Admin session.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CreateSmbUserRequest>(generator)),
                    result: Some(gen_schema::<SmbUser>(generator)),
                },
                Method {
                    name: "smb.user.delete",
                    desc: "Remove the user's Samba password entry and delete the Linux system account. Requires the SMB protocol and an unscoped Operator or Admin session.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("username", "SMB username to delete.")),
                    result: None,
                },
                Method {
                    name: "smb.user.set_password",
                    desc: "Change an existing SMB user's Samba password. Requires the SMB protocol and an unscoped Operator or Admin session.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_two(
                        "username",
                        "Existing SMB username.",
                        "password",
                        "New password.",
                    )),
                    result: None,
                },
            ],
        ),
        // ── SMB groups ───────────────────────────────────────────────────
        (
            "SMB Groups",
            vec![
                Method {
                    name: "smb.group.list",
                    desc: "List SMB-managed groups (GIDs in the 3000-3999 range) read from `/etc/group`, including members.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<SmbGroup>>(generator)),
                },
                Method {
                    name: "smb.group.create",
                    desc: "Create a Linux system group (GID auto-assigned from the SMB range, 3000+) used for SMB access control. Requires an unscoped Operator or Admin session.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Group name to create.")),
                    result: Some(gen_schema::<SmbGroup>(generator)),
                },
                Method {
                    name: "smb.group.delete",
                    desc: "Delete the SMB-managed Linux group via `groupdel`. Requires an unscoped Operator or Admin session.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Group name to delete.")),
                    result: None,
                },
                Method {
                    name: "smb.group.add_member",
                    desc: "Add an existing user to an existing SMB group via `usermod -aG`. Requires an unscoped Operator or Admin session.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_two(
                        "group",
                        "Group name.",
                        "user",
                        "Username to add.",
                    )),
                    result: None,
                },
                Method {
                    name: "smb.group.remove_member",
                    desc: "Remove a user from an SMB group via `gpasswd -d`. Requires an unscoped Operator or Admin session.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_two(
                        "group",
                        "Group name.",
                        "user",
                        "Username to remove.",
                    )),
                    result: None,
                },
            ],
        ),
        // ── Active Directory ────────────────────────────────────────────
        (
            "Active Directory",
            vec![
                Method {
                    name: "domain.status",
                    desc: "Report AD membership: joined state, realm, trust health (wbinfo -t), DC reachability, and clock skew.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<DomainStatus>(generator)),
                },
                Method {
                    name: "domain.join",
                    desc: "Join an Active Directory domain. Runs preflight (DNS SRV, DC reachability, clock skew) before touching Kerberos; the admin credential is used once over stdin and never stored. Configuration rolls back on any failure.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<JoinDomainRequest>(generator)),
                    result: Some(gen_schema::<DomainStatus>(generator)),
                },
                Method {
                    name: "domain.leave",
                    desc: "Leave the AD domain. With credentials the computer account is removed from AD; with force=true the leave is local-only and the account goes stale.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<LeaveDomainRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "domain.user.list",
                    desc: "Search domain users by account-name prefix (min 2 chars, capped at 50). Live winbind query — domain users are never copied into NASty.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "prefix",
                        "Account name prefix to search for.",
                    )),
                    result: Some(gen_schema::<Vec<DomainPrincipal>>(generator)),
                },
                Method {
                    name: "domain.group.list",
                    desc: "Search domain groups by name prefix (min 2 chars, capped at 50).",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "prefix",
                        "Group name prefix to search for.",
                    )),
                    result: Some(gen_schema::<Vec<DomainPrincipal>>(generator)),
                },
            ],
        ),
        // ── Active Directory: Domain Controller ──────────────────────────
        (
            "Active Directory: Domain Controller",
            vec![
                Method {
                    name: "dc.status",
                    desc: "Report this box's Domain Controller role: hosting state, realm, workgroup, DNS forwarder, and samba-dc.service health.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<DcStatus>(generator)),
                },
                Method {
                    name: "dc.provision",
                    desc: "Provision a brand-new Active Directory domain on this box (Samba AD DC, internal DNS). Exactly one DC per domain; refuses when the box is domain-joined. The Administrator password is set over stdin and never logged. Returns { status, warnings }.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<ProvisionRequest>(generator)),
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "status": gen_schema::<DcStatus>(generator),
                            "warnings": {
                                "type": "array",
                                "items": {"type": "string"},
                                "description": "Operator-facing warnings surfaced during provisioning (e.g. externally-managed network config)."
                            }
                        },
                        "required": ["status", "warnings"]
                    })),
                },
                Method {
                    name: "dc.demote",
                    desc: "Demote the DC — DESTROYS the hosted domain (typed-realm confirmation required). Takes a final domain backup into /fs when a filesystem exists, then tears the role down.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<DemoteRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "dc.backup",
                    desc: "Run `samba-tool domain backup offline` into a /fs-jailed directory and return the tarball path. Ship it offsite with a backup profile.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "dest",
                        "Backup target directory; must resolve under /fs and be empty or absent.",
                    )),
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "path": {"type": "string", "description": "Path to the written backup tarball."}
                        },
                        "required": ["path"]
                    })),
                },
                Method {
                    name: "dc.user.list",
                    desc: "List domain users (Admin — enumerates the hosted directory).",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<DcPrincipal>>(generator)),
                },
                Method {
                    name: "dc.user.create",
                    desc: "Create a domain user via `samba-tool user create`. The password is fed over stdin (prompt + confirmation) — never argv, never logged.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "required": ["name", "password"],
                        "properties": {
                            "name": { "type": "string", "description": "Domain username (sAMAccountName)." },
                            "password": { "type": "string", "description": "Initial password. Sent over stdin — never argv, never logged." },
                            "given_name": { "type": "string", "description": "Optional given (first) name." },
                            "surname": { "type": "string", "description": "Optional surname (last) name." }
                        }
                    })),
                    result: None,
                },
                Method {
                    name: "dc.user.delete",
                    desc: "Delete a domain user via `samba-tool user delete`.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Domain username to delete.")),
                    result: None,
                },
                Method {
                    name: "dc.user.set_password",
                    desc: "Reset a domain user's password via `samba-tool user setpassword`. Sent over stdin — never argv, never logged.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_two(
                        "name",
                        "Domain username.",
                        "password",
                        "New password. Sent over stdin — never argv, never logged.",
                    )),
                    result: None,
                },
                Method {
                    name: "dc.user.enable",
                    desc: "Enable a previously disabled domain user account via `samba-tool user enable`.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Domain username to enable.")),
                    result: None,
                },
                Method {
                    name: "dc.user.disable",
                    desc: "Disable a domain user account via `samba-tool user disable` — the account remains but cannot authenticate.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Domain username to disable.")),
                    result: None,
                },
                Method {
                    name: "dc.group.list",
                    desc: "List domain groups (Admin — enumerates the hosted directory).",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<DcPrincipal>>(generator)),
                },
                Method {
                    name: "dc.group.create",
                    desc: "Create a domain security group via `samba-tool group add`.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Domain group name to create.")),
                    result: None,
                },
                Method {
                    name: "dc.group.delete",
                    desc: "Delete a domain group via `samba-tool group delete`.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Domain group name to delete.")),
                    result: None,
                },
                Method {
                    name: "dc.group.add_member",
                    desc: "Add a member to a domain group via `samba-tool group addmembers`.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_two(
                        "group",
                        "Domain group name.",
                        "member",
                        "Username to add to the group.",
                    )),
                    result: None,
                },
                Method {
                    name: "dc.group.remove_member",
                    desc: "Remove a member from a domain group via `samba-tool group removemembers`.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_two(
                        "group",
                        "Domain group name.",
                        "member",
                        "Username to remove from the group.",
                    )),
                    result: None,
                },
                Method {
                    name: "dc.computer.list",
                    desc: "List joined computers (Admin — enumerates the hosted directory).",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<DcPrincipal>>(generator)),
                },
            ],
        ),
        // ── Backup ───────────────────────────────────────────────────────
        (
            "Backup",
            vec![
                Method {
                    name: "backup.status",
                    desc: "Report whether any backup is currently running and which profile id it belongs to. Requires an unscoped session.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<BackupStatus>(generator)),
                },
                Method {
                    name: "backup.profile.list",
                    desc: "Return all configured backup profiles. Requires an unscoped session.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<BackupProfile>>(generator)),
                },
                Method {
                    name: "backup.schedule.list",
                    desc: "Return enabled backup schedules with their next nominal UTC cron occurrence. Requires an unscoped session.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<BackupScheduleEntry>>(generator)),
                },
                Method {
                    name: "backup.profile.get",
                    desc: "Return a single backup profile by id. Requires an unscoped session.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Backup profile identifier.")),
                    result: Some(gen_schema::<BackupProfile>(generator)),
                },
                Method {
                    name: "backup.profile.create",
                    desc: "Create a new backup profile (name, sources, target, password, retention) and persist it to `/var/lib/nasty/backups.json`. Returns the stored profile with an auto-assigned 8-char UUID id when the caller leaves `id` empty.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<BackupProfile>(generator)),
                    result: Some(gen_schema::<BackupProfile>(generator)),
                },
                Method {
                    name: "backup.profile.update",
                    desc: "Replace the backup profile identified by `id` with the supplied profile body. The handler reads `id` from params *and* deserializes the same params object into BackupProfile — send the full BackupProfile shape with `id` populated.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<BackupProfile>(generator)),
                    result: Some(gen_schema::<BackupProfile>(generator)),
                },
                Method {
                    name: "backup.profile.delete",
                    desc: "Remove the backup profile with the given id from persisted state.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Backup profile identifier.")),
                    result: None,
                },
                Method {
                    name: "backup.run",
                    desc: "Spawn a background task that runs the profile's backup (auto-initializing the repo if needed, then pruning per the retention policy). Returns a BackupJob handle immediately; poll backup.jobs.get / backup.jobs.list to watch the Pending → Running → Succeeded|Failed transition. Returns an `AlreadyRunning` error if another job for the same profile is in flight.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Backup profile identifier.")),
                    result: Some(gen_schema::<nasty_backup::jobs::BackupJob>(generator)),
                },
                Method {
                    name: "backup.snapshots",
                    desc: "List all snapshots stored in the profile's repository (id, time, hostname, paths, tags). Requires an unscoped session.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Backup profile identifier.")),
                    result: Some(gen_schema::<Vec<BackupSnapshot>>(generator)),
                },
                Method {
                    name: "backup.restore",
                    desc: "Restore a whole snapshot into a destination under /fs. Validates the destination (jailed to a mounted filesystem, non-empty destinations require allow_overwrite) then spawns a background Restore job; poll backup.jobs.get for progress_fraction and completion. Returns a BackupJob handle immediately.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "required": ["id", "snapshot_id", "dest"],
                        "properties": {
                            "id": { "type": "string", "description": "Backup profile identifier (identifies the repo + credentials)." },
                            "snapshot_id": { "type": "string", "description": "Snapshot id to restore (from backup.snapshots)." },
                            "dest": { "type": "string", "description": "Absolute destination path; must resolve under /fs." },
                            "allow_overwrite": { "type": "boolean", "description": "Permit restoring into a non-empty destination (default false)." }
                        }
                    })),
                    result: Some(gen_schema::<nasty_backup::jobs::BackupJob>(generator)),
                },
                Method {
                    name: "backup.repo.init",
                    desc: "Initialize a fresh rustic repository at the profile's target using its password, then mark the profile as `repo_initialized`. Returns a BackupJob handle immediately; init can take 30+ seconds on remote REST / S3 targets so the actual work runs in the background and the caller polls backup.jobs.get for completion.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Backup profile identifier.")),
                    result: Some(gen_schema::<nasty_backup::jobs::BackupJob>(generator)),
                },
                Method {
                    name: "backup.repo.check",
                    desc: "Run a rustic repository integrity check (`repo.check`) on the profile's target repo. Returns a BackupJob handle immediately; check can take minutes on large repos and the caller polls backup.jobs.get for the result.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Backup profile identifier.")),
                    result: Some(gen_schema::<nasty_backup::jobs::BackupJob>(generator)),
                },
                Method {
                    name: "backup.jobs.list",
                    desc: "List active and recently-finished backup jobs (init / run / check), newest first. Optional `profile_id` filter narrows the list to one profile. Terminal jobs are GC'd one hour after they finish, so this returns a bounded window rather than full history. Requires an unscoped session.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "profile_id": {
                                "type": "string",
                                "description": "Optional profile id filter; omit to list jobs across all profiles."
                            }
                        }
                    })),
                    result: Some(gen_schema::<Vec<nasty_backup::jobs::BackupJob>>(generator)),
                },
                Method {
                    name: "backup.jobs.get",
                    desc: "Return one backup job by id. 404-equivalent error when the id is unknown (job never existed or was GC'd after its retention window). Requires an unscoped session.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "id",
                        "Backup job identifier (UUID returned by backup.repo.init / backup.run / backup.repo.check).",
                    )),
                    result: Some(gen_schema::<nasty_backup::jobs::BackupJob>(generator)),
                },
                Method {
                    name: "backup.secrets_status",
                    desc: "Report whether systemd-creds is available on this host and which backend (`tpm-and-host` / `host-only`) it would use to encrypt new backup secrets. Surfaced as the status pill on the Backups page so operators can tell at a glance whether their stored passwords / cloud keys are encrypted at rest.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<nasty_common::secrets::SecretsStatus>(
                        generator,
                    )),
                },
            ],
        ),
        // ── VMs ──────────────────────────────────────────────────────────
        (
            "VMs",
            vec![
                Method {
                    name: "vm.capabilities",
                    desc: "Report host VM capabilities (KVM availability, UEFI firmware availability, CPU arch, and PCI devices available for passthrough).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<VmCapabilities>(generator)),
                },
                Method {
                    name: "vm.list",
                    desc: "List all VMs with their current status (config plus running/pid/vnc_port).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<VmStatus>>(generator)),
                },
                Method {
                    name: "vm.get",
                    desc: "Return full status (config plus running/pid/vnc_port) for a single VM by id.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "VM identifier.")),
                    result: Some(gen_schema::<VmStatus>(generator)),
                },
                Method {
                    name: "vm.create",
                    desc: "Create a new VM config from the supplied spec (name, CPUs, memory, disks, networks, passthrough devices, boot options, etc.).",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CreateVmRequest>(generator)),
                    result: Some(gen_schema::<VmConfig>(generator)),
                },
                Method {
                    name: "vm.disk.create",
                    desc: "Create a managed block disk under `vms/<name>` on the selected filesystem.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CreateVmDiskRequest>(generator)),
                    result: Some(gen_schema::<Subvolume>(generator)),
                },
                Method {
                    name: "vm.disk.candidates",
                    desc: "List visible block volumes and their configured VM, CSI, export, and local mount consumers. Empty consumers is not proof of an empty disk.",
                    role: MethodRole::Operator,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<VmDiskCandidate>>(generator)),
                },
                Method {
                    name: "vm.update",
                    desc: "Apply partial edits to an existing VM's config (name, CPUs, memory, disks, networks, passthrough, CD-ROMs, boot order, UEFI, autostart, etc.). Hardware changes require the VM to be stopped.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<UpdateVmRequest>(generator)),
                    result: Some(gen_schema::<VmConfig>(generator)),
                },
                Method {
                    name: "vm.delete",
                    desc: "Delete the VM config identified by `id` (does not remove backing disk subvolumes).",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "VM identifier.")),
                    result: None,
                },
                Method {
                    name: "vm.start",
                    desc: "Launch QEMU for the VM identified by `id` and return its updated status.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "VM identifier.")),
                    result: Some(gen_schema::<VmStatus>(generator)),
                },
                Method {
                    name: "vm.stop",
                    desc: "Gracefully stop the running VM identified by `id` (ACPI shutdown via QMP).",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "VM identifier.")),
                    result: None,
                },
                Method {
                    name: "vm.kill",
                    desc: "Force-terminate the QEMU process for a running VM by `id` (ungraceful — used when `vm.stop` won't return).",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "VM identifier.")),
                    result: None,
                },
                Method {
                    name: "vm.snapshot",
                    desc: "Snapshot every block subvolume backing a VM under a shared name, freezing the guest filesystem via QMP `guest-fsfreeze-freeze` first if the VM is running.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<SnapshotVmRequest>(generator)),
                    result: Some(gen_schema::<Vec<VmDiskSubvolume>>(generator)),
                },
                Method {
                    name: "vm.clone",
                    desc: "Clone a stopped VM by COW-cloning each of its disk subvolumes and creating a new VM config that points at those clones.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<CloneVmRequest>(generator)),
                    result: Some(gen_schema::<VmConfig>(generator)),
                },
            ],
        ),
        // ── VM disk images ───────────────────────────────────────────────
        (
            "VM Disk Images",
            vec![
                Method {
                    name: "vm.images.list",
                    desc: "List VM image files found under `vms/images` across all mounted filesystems, with per-image name/path/filesystem/size/format/compression, plus a flag indicating whether any such directory exists.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "subvolume_exists": {"type": "boolean", "description": "True if at least one `vms/images` directory was found."},
                            "images": {
                                "type": "array",
                                "items": {"type": "object", "description": "Image entry — name, path, filesystem, size, format, compression."}
                            }
                        },
                        "required": ["subvolume_exists", "images"]
                    })),
                },
                Method {
                    name: "vm.images.ensure",
                    desc: "Ensure the `vms/images` directory exists on the named filesystem (creating it, and migrating from legacy `.nasty/images` if present); return the absolute images directory path.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("filesystem", "Filesystem name.")),
                    result: Some(
                        serde_json::json!({"type": "string", "description": "Absolute path to the images directory."}),
                    ),
                },
                Method {
                    name: "vm.images.import_info",
                    desc: "Pre-flight inspection for the disk-import WebSocket — return format, virtual size, actual size, and (if applicable) compression for a VM image file under `vms/images` on the named filesystem.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_two(
                        "filesystem",
                        "Filesystem name.",
                        "name",
                        "Image filename.",
                    )),
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "format": {"type": "string", "description": "Image format (qcow2, raw, …)."},
                            "virtual_size": {"type": "integer", "minimum": 0},
                            "actual_size": {"type": "integer", "minimum": 0},
                            "compression": {"type": ["string", "null"], "description": "Compression algorithm if any."}
                        },
                        "required": ["format", "virtual_size", "actual_size"]
                    })),
                },
            ],
        ),
        // ── Apps (Docker-managed application platform) ───────────────────
        (
            "Apps",
            vec![
                Method {
                    name: "apps.status",
                    desc: "Return runtime status of the apps subsystem (enabled flag, Docker running, app count, memory usage, storage path/health, Docker version, total disk usage).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<AppsStatus>(generator)),
                },
                Method {
                    name: "apps.list",
                    desc: "List every NASty-managed app (both simple and compose), returning each one's high-level App record.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<App>>(generator)),
                },
                Method {
                    name: "apps.get",
                    desc: "Return the high-level App record (name, image, status, kind, containers, ports, unsafe_mode, proxy_disabled_reason) for a single named app.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "App name.")),
                    result: Some(gen_schema::<App>(generator)),
                },
                Method {
                    name: "apps.config",
                    desc: "Return the deployed configuration of a named simple app (image, ports, env, volumes, resource limits, allow_unsafe), with env entries tagged where they match the image's own defaults so the WebUI Edit form can grey them out.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "App name.")),
                    result: Some(gen_schema::<AppConfig>(generator)),
                },
                Method {
                    name: "apps.stats",
                    desc: "Return live CPU / memory / network / block-IO stats for every NASty-managed app, summed across containers for compose apps.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<AppStats>>(generator)),
                },
                Method {
                    name: "apps.logs",
                    desc: "Return Docker logs for a named simple app's container (the `nasty-<name>` container), defaulting to the last 100 lines unless `tail` overrides it.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "name": {"type": "string", "description": "App name."},
                            "tail": {"type": "integer", "minimum": 0, "default": 100, "description": "Number of log lines from the tail."}
                        },
                        "required": ["name"]
                    })),
                    result: Some(
                        serde_json::json!({"type": "string", "description": "Concatenated log lines."}),
                    ),
                },
                Method {
                    name: "apps.container.logs",
                    desc: "Return Docker logs for an arbitrary container by ID or name (no `nasty-` prefix assumed), defaulting to the last 100 lines unless `tail` overrides it.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "container_id": {"type": "string", "description": "Container ID or name."},
                            "tail": {"type": "integer", "minimum": 0, "default": 100}
                        },
                        "required": ["container_id"]
                    })),
                    result: Some(
                        serde_json::json!({"type": "string", "description": "Concatenated log lines."}),
                    ),
                },
                Method {
                    name: "apps.inspect",
                    desc: "Return the raw Docker `inspect` JSON for a named simple app's container as an untyped object.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "App name.")),
                    result: Some(
                        serde_json::json!({"type": "object", "description": "Raw Docker `inspect` payload — shape follows the Docker API."}),
                    ),
                },
                Method {
                    name: "apps.inspect_image",
                    desc: "Inspect a container image (registry/local) and return its declared ports, VOLUME bind paths, runtime user, and any known sub-path recipe — used by the install wizard to prefill the form.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "required": ["image"],
                        "properties": {
                            "image": {"type": "string", "description": "Image reference (`repo:tag` or `repo@digest`)."},
                            "registry_credential_id": {"type": ["string", "null"], "description": "Optional named credential pin. Using it requires an unscoped Admin session."}
                        }
                    })),
                    result: Some(gen_schema::<ImageInspectResult>(generator)),
                },
                Method {
                    name: "apps.registry_credentials.list",
                    desc: "List redacted named Docker registry credentials. Secrets and ciphertext are never returned. Requires an unscoped Admin session.",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<RegistryCredential>>(generator)),
                },
                Method {
                    name: "apps.registry_credentials.create",
                    desc: "Create a named Docker registry credential encrypted at rest with systemd-creds. The registry host is canonicalized and immutable. Requires an unscoped Admin session.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<CreateRegistryCredentialRequest>(
                        generator,
                    )),
                    result: Some(gen_schema::<RegistryCredential>(generator)),
                },
                Method {
                    name: "apps.registry_credentials.update",
                    desc: "Update a registry credential label, username, and optionally its password/token. Omit secret to retain it. Requires an unscoped Admin session.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<UpdateRegistryCredentialRequest>(
                        generator,
                    )),
                    result: Some(gen_schema::<RegistryCredential>(generator)),
                },
                Method {
                    name: "apps.registry_credentials.delete",
                    desc: "Delete an unreferenced registry credential. Refuses while any app pins it. Requires an unscoped Admin session.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("id", "Registry credential UUID.")),
                    result: None,
                },
                Method {
                    name: "apps.caddy.routes",
                    desc: "Return every route Caddy is currently serving (engine-owned and static), enriched with on-disk TLS cert info for host-match rows — powers the Ingress overview page.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<CaddyRouteSummary>>(generator)),
                },
                Method {
                    name: "apps.check_ports",
                    desc: "Check a list of host ports for conflicts against other managed apps and system listeners, returning each conflicting port and what is using it.",
                    role: MethodRole::Any,
                    params: MethodParams::Schema(gen_schema::<CheckPortsRequest>(generator)),
                    result: Some(gen_schema::<Vec<PortConflict>>(generator)),
                },
                Method {
                    name: "apps.check_devices",
                    desc: "Stat a list of host device paths and report which are missing, including whether the parent directory exists to distinguish \"device absent\" from \"kernel module not loaded\".",
                    role: MethodRole::Any,
                    params: MethodParams::Schema(gen_schema::<CheckDevicesRequest>(generator)),
                    result: Some(gen_schema::<Vec<DeviceMissing>>(generator)),
                },
                Method {
                    name: "apps.check_volumes",
                    desc: "Parse a docker-compose YAML and report bind-mount source paths whose host owner does not match the container's runtime user (or whose source path is missing).",
                    role: MethodRole::Any,
                    params: MethodParams::Schema(gen_schema::<CheckVolumesRequest>(generator)),
                    result: Some(gen_schema::<Vec<VolumeMismatch>>(generator)),
                },
                Method {
                    name: "apps.check_compose",
                    desc: "Validate a docker-compose YAML the way deploy will: in-process YAML syntax check, then `docker compose config` schema validation, returning per-line diagnostics for the editor to underline.",
                    role: MethodRole::Any,
                    params: MethodParams::Schema(gen_schema::<CheckComposeRequest>(generator)),
                    result: Some(gen_schema::<CheckComposeResult>(generator)),
                },
                Method {
                    name: "apps.appdata.status",
                    desc: "Progress/outcome of the current or most recent appdata relocation, or null if none has run since engine start.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Option<AppdataRelocateStatus>>(generator)),
                },
                Method {
                    name: "apps.appdata.relocate",
                    desc: "Move the appdata subvolume to another filesystem and flip the stable /appdata symlink: stops apps that bind /appdata, copies with ownership preserved, switches, restarts them. The old copy is left in place for the operator to delete after verifying.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one(
                        "filesystem",
                        "Target filesystem name (the <X> of /fs/<X>).",
                    )),
                    result: None,
                },
                Method {
                    name: "apps.enable",
                    desc: "Enable the apps runtime on this box (optionally pinning the storage filesystem) and start Docker.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<EnableAppsRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "apps.disable",
                    desc: "Disable the apps runtime on this box (stop Docker and clear the persisted enabled flag in AppsConfig).",
                    role: MethodRole::Admin,
                    params: MethodParams::None,
                    result: None,
                },
                Method {
                    name: "apps.install",
                    desc: "Deploy a new simple (single-container) app: validate bind mounts, pull the image, create volume dirs with the image's runtime uid/gid, start the container, and optionally wire up subdomain or path-prefix ingress.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<InstallAppRequest>(generator)),
                    result: Some(gen_schema::<App>(generator)),
                },
                Method {
                    name: "apps.update",
                    desc: "Update a previously installed simple app in place by re-running the install pipeline against the new InstallAppRequest (same shape as install).",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<InstallAppRequest>(generator)),
                    result: Some(gen_schema::<App>(generator)),
                },
                Method {
                    name: "apps.remove",
                    desc: "Remove a named simple app (stop + delete the container, clean up volume dirs, remove the Caddy ingress) and asynchronously reapply TLS so Caddy stops renewing any orphaned subdomain cert.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "App name.")),
                    result: None,
                },
                Method {
                    name: "apps.start",
                    desc: "Start a previously stopped named app (simple container or compose project).",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "App name.")),
                    result: None,
                },
                Method {
                    name: "apps.stop",
                    desc: "Stop a named app (simple container or compose project) without removing it.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "App name.")),
                    result: None,
                },
                Method {
                    name: "apps.restart",
                    desc: "Restart a named app (simple container or compose project).",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "App name.")),
                    result: None,
                },
                Method {
                    name: "apps.pull",
                    desc: "Pull the latest image(s) for a named app through the Docker API with its registry credential binding, then recreate the container(s) while preserving app configuration.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "App name.")),
                    result: Some(gen_schema::<App>(generator)),
                },
                Method {
                    name: "apps.prune",
                    desc: "Prune unused Docker images and volumes, returning the number of images removed and the bytes reclaimed.",
                    role: MethodRole::Operator,
                    params: MethodParams::None,
                    result: Some(gen_schema::<PruneResult>(generator)),
                },
                Method {
                    name: "apps.exec_command",
                    desc: "Return the `docker exec -it <container> <shell>` command string for opening an interactive shell into a named app, probing /bin/bash, /bin/sh, /bin/ash to find an available shell.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "App name.")),
                    result: Some(
                        serde_json::json!({"type": "string", "description": "Full `docker exec` command line."}),
                    ),
                },
                Method {
                    name: "apps.fix_volume_perms",
                    desc: "Chown an existing, non-symlink host bind-mount source path to the given uid/gid (optionally recursively), enforcing the same forbidden-bind validation as compose deploys. Requires an unscoped Admin session.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<FixVolumePermsRequest>(generator)),
                    result: Some(serde_json::json!({
                        "type": "object",
                        "properties": {"ok": {"type": "boolean", "enum": [true]}},
                        "required": ["ok"]
                    })),
                },
                Method {
                    name: "apps.compose.get",
                    desc: "Return the raw docker-compose.yml and operator-provided .env file contents for a named compose-based app.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Compose app name.")),
                    result: Some(gen_schema::<ComposeContent>(generator)),
                },
                Method {
                    name: "apps.compose.logs",
                    desc: "Return aggregated `docker compose logs` output for a named compose app, defaulting to the last 100 lines unless `tail` overrides it.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(serde_json::json!({
                        "type": "object",
                        "properties": {
                            "name": {"type": "string"},
                            "tail": {"type": "integer", "minimum": 0, "default": 100}
                        },
                        "required": ["name"]
                    })),
                    result: Some(serde_json::json!({"type": "string"})),
                },
                Method {
                    name: "apps.compose.install",
                    desc: "Deploy a new compose-based app by writing its docker-compose.yml to disk, pre-creating bind-mount dirs with the right ownership, running `docker compose up -d`, and auto-creating an ingress for the first exposed TCP port.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<InstallComposeRequest>(generator)),
                    result: Some(gen_schema::<App>(generator)),
                },
                Method {
                    name: "apps.compose.update",
                    desc: "Overwrite a compose app's docker-compose.yml, resolve and pull effective images through the Docker API, pre-create newly added bind-mount sources, and apply the config without implicit CLI pulls.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<InstallComposeRequest>(generator)),
                    result: Some(gen_schema::<App>(generator)),
                },
                Method {
                    name: "apps.compose.remove",
                    desc: "Tear down a compose app via `docker compose down -v --remove-orphans`, delete its project directory, and remove its Caddy ingress.",
                    role: MethodRole::Admin,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Compose app name.")),
                    result: None,
                },
                Method {
                    name: "apps.compose.set_startup",
                    desc: "Set NASty-managed startup ordering for a compose stack (#437): when managed, the engine forces `restart: \"no\"` and brings the stack up at boot in the configured order with a settle delay; when unmanaged, the stack reverts to its compose file's own restart policy.",
                    role: MethodRole::Admin,
                    params: MethodParams::Schema(gen_schema::<SetComposeStartupRequest>(generator)),
                    result: None,
                },
                Method {
                    name: "apps.compose.startup.list",
                    desc: "List every compose stack's startup config (managed flag, order, delay), sorted by order then name — powers the WebUI's Startup-order view.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<ComposeStartupEntry>>(generator)),
                },
                Method {
                    name: "apps.ingress.list",
                    desc: "List all per-app reverse-proxy ingresses currently registered in Caddy (name, host_port, path, optional subdomain).",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<AppIngress>>(generator)),
                },
                Method {
                    name: "apps.ingress.set",
                    desc: "Set (or replace) an app's Caddy reverse-proxy ingress, gated on a subdomain-conflict check, persisting subdomain mode and asynchronously reapplying TLS automation so a new subdomain gets a cert immediately.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<SetIngressRequest>(generator)),
                    result: Some(gen_schema::<AppIngress>(generator)),
                },
                Method {
                    name: "apps.ingress.remove",
                    desc: "Remove an app's Caddy ingress route, clear the persisted subdomain choice, and asynchronously reapply TLS automation so Caddy stops trying to renew the orphaned cert.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "App name.")),
                    result: None,
                },
                Method {
                    name: "apps.ingress.check_conflict",
                    desc: "Best-effort read-only lookup that returns a human-readable \"in use by X\" reason if the proposed subdomain conflicts with another app or the WebUI hostname, or an empty string when the choice is clear.",
                    role: MethodRole::Any,
                    params: MethodParams::AdHoc(ad_hoc_two(
                        "name",
                        "App name (for self-exclusion).",
                        "subdomain",
                        "Proposed subdomain.",
                    )),
                    result: Some(
                        serde_json::json!({"type": "string", "description": "Conflict reason, or empty when no conflict."}),
                    ),
                },
                Method {
                    name: "apps.networks.list",
                    desc: "List Docker networks NASty can manage — merges live Docker state with persisted managed-network specs and annotates each with exists/managed/attached_apps.",
                    role: MethodRole::Any,
                    params: MethodParams::None,
                    result: Some(gen_schema::<Vec<NetworkSummary>>(generator)),
                },
                Method {
                    name: "apps.networks.create",
                    desc: "Create a NASty-managed Docker network (bridge/macvlan/ipvlan) on a validated host parent interface and persist the spec for boot reconcile.",
                    role: MethodRole::Operator,
                    params: MethodParams::Schema(gen_schema::<ManagedNetwork>(generator)),
                    result: None,
                },
                Method {
                    name: "apps.networks.remove",
                    desc: "Remove a NASty-managed Docker network. Refuses while any container is still attached.",
                    role: MethodRole::Operator,
                    params: MethodParams::AdHoc(ad_hoc_one("name", "Network name.")),
                    result: None,
                },
            ],
        ),
    ]
}
