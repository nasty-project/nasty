//! RPC arms in the `system.*` domain. Extracted from the historical
//! 231-arm `match` in `router.rs`. Returns `Some(response)` when the
//! method matches, `None` when it falls through to another domain.

#![allow(unused_imports, unused_variables)]

use nasty_common::{ErrorCode, Request, Response};
use serde::Deserialize;

use super::*;
use crate::AppState;
use crate::auth::{Role, Session};

/// Accept one bare public-key line, with an optional comment. OpenSSH decides
/// which algorithms and key encodings are valid; no algorithm allowlist here.
async fn validate_ssh_public_key(key: &str) -> Result<(), String> {
    use base64::Engine;
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};

    let invalid = || "Invalid SSH public key".to_string();
    if key.is_empty() || key.contains(['\n', '\r', '\0']) {
        return Err("Expected a single SSH public key line".to_string());
    }
    let mut fields = key.split_ascii_whitespace();
    let key_type = fields.next().ok_or_else(invalid)?;
    let encoded = fields.next().ok_or_else(invalid)?;
    let blob = STANDARD
        .decode(encoded)
        .or_else(|_| STANDARD_NO_PAD.decode(encoded))
        .map_err(|_| invalid())?;
    // ssh-keygen also reads known_hosts and authorized_keys options. Require
    // the bare public-key format by matching the first field to the SSH wire
    // blob's length-prefixed type; leave the rest of the blob to OpenSSH.
    let length = blob.get(..4).ok_or_else(invalid)?;
    let length = u32::from_be_bytes(length.try_into().expect("four bytes")) as usize;
    if blob.get(4..).and_then(|rest| rest.get(..length)) != Some(key_type.as_bytes()) {
        return Err(invalid());
    }
    let input = format!("{key}\n");
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        nasty_common::cmd::run_with_input(
            "ssh-keygen",
            &["-l", "-f", "/dev/stdin"],
            input.as_bytes(),
        ),
    )
    .await
    .map_err(|_| {
        tracing::warn!("SSH public key validation timed out");
        "SSH public key validation timed out".to_string()
    })?
    .map_err(|e| format!("Could not validate SSH public key: {e}"))?;
    if !output.status.success() {
        return Err(invalid());
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct CustomRuleUpdateParams {
    id: String,
    #[serde(flatten)]
    input: nasty_system::firewall::CustomRuleInput,
}

/// Warnings (never errors) for a custom rule that overlaps an app port already
/// allowed by the generated Docker forward policy.
pub(crate) fn docker_overlap_warnings(
    rule: &nasty_system::firewall::CustomRule,
    published: &[nasty_system::firewall::PublishedAppPort],
) -> Vec<String> {
    use nasty_system::firewall::Transport;
    let proto = match rule.transport {
        Transport::Tcp => "tcp",
        Transport::Udp => "udp",
    };
    published
        .iter()
        .filter(|p| p.transport == proto && p.host_port >= rule.from && p.host_port <= rule.to)
        .map(|p| {
            format!(
                "{}/{} is already allowed for app '{}' by the Docker forward policy",
                proto, p.host_port, p.app
            )
        })
        .collect()
}

/// Gather the host ports currently published by Docker apps (mirrors
/// `system.firewall.status`) so `custom.add`/`custom.update` can compute
/// overlap warnings.
async fn published_ports(state: &AppState) -> Vec<nasty_system::firewall::PublishedAppPort> {
    match state.apps.list().await {
        Ok(apps) => apps
            .iter()
            .flat_map(|app| {
                app.ports
                    .iter()
                    .map(move |p| nasty_system::firewall::PublishedAppPort {
                        app: app.name.clone(),
                        host_port: p.host_port,
                        container_port: p.container_port,
                        transport: p.protocol.to_ascii_lowercase(),
                    })
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

pub(super) async fn try_route(
    req: &Request,
    state: &AppState,
    session: &Session,
) -> Option<Response> {
    if req.method.starts_with("system.webui.")
        && let Some(response) = require_root_equivalent(req, session, "webui_listener_management")
    {
        return Some(response);
    }
    if let Some(message) = system_inventory_access_error(&req.method, session) {
        return Some(err(req, message));
    }
    Some(match req.method.as_str() {
        "system.info" => ok(req, state.system.info().await),
        "system.health" => ok(req, state.system.health().await),
        "system.status" => {
            // Cheap path for the sidebar band, which polls frequently: serve a
            // cached result when it's <10s old, else rebuild and cache.
            {
                let cache = state.status_cache.lock().await;
                if let Some((ts, ref cached)) = *cache
                    && ts.elapsed() < std::time::Duration::from_secs(10)
                {
                    return Some(ok(req, cached.clone()));
                }
            }
            let (status, revision) = build_system_status(state).await;
            let mut cache = state.status_cache.lock().await;
            if revision == state.alerts.revision() {
                *cache = Some((std::time::Instant::now(), status.clone()));
            }
            ok(req, status)
        }
        "system.operations.list" => ok(
            req,
            build_operations(state, session.filesystem.as_deref()).await,
        ),
        "system.custom_config.get" => match custom_config_get().await {
            Ok(config) => ok(req, config),
            Err(e) => err(req, format!("read /etc/nixos/custom.nix: {e}")),
        },
        "system.hardware.iommu" => ok(req, nasty_system::hardware::iommu_groups().await),
        "system.hardware.summary" => ok(req, nasty_system::hardware::system_summary().await),
        "system.secure_boot.readiness" => ok(req, nasty_system::secure_boot::readiness().await),
        "system.secure_boot.enrollment.status" => {
            ok(req, state.secure_boot_enrollment.status().await)
        }
        "system.secure_boot.enrollment.begin" => {
            if session.role != Role::Admin {
                return Some(err(req, "admin only".to_string()));
            }
            match state.secure_boot_enrollment.begin(&session.username).await {
                Ok(s) => ok(req, s),
                Err(e) => err(req, e.to_string()),
            }
        }
        "system.secure_boot.enrollment.abort" => {
            if session.role != Role::Admin {
                return Some(err(req, "admin only".to_string()));
            }
            let reason = str_param(req, "reason")
                .unwrap_or("operator aborted")
                .to_string();
            match state
                .secure_boot_enrollment
                .abort(&session.username, &reason)
                .await
            {
                Ok(s) => ok(req, s),
                Err(e) => err(req, e.to_string()),
            }
        }
        "system.secure_boot.enrollment.rebuild" => {
            if session.role != Role::Admin {
                return Some(err(req, "admin only".to_string()));
            }
            match state.secure_boot_enrollment.rebuild().await {
                Ok(()) => ok(req, serde_json::json!({ "triggered": true })),
                Err(e) => err(req, e.to_string()),
            }
        }
        "system.secure_boot.enrollment.complete" => {
            if session.role != Role::Admin {
                return Some(err(req, "admin only".to_string()));
            }
            match state
                .secure_boot_enrollment
                .complete(&session.username)
                .await
            {
                Ok(s) => ok(req, s),
                Err(e) => err(req, e.to_string()),
            }
        }
        "system.rdma.status" => ok(req, nasty_system::rdma::status().await),
        "system.rdma.set" => match parse_params::<nasty_system::rdma::RdmaSetRequest>(req) {
            Ok(p) => {
                if !p.enabled {
                    // Refuse while share config still expects RDMA —
                    // disabling under live consumers would strand them
                    // (nvmet-rdma port writes fail, iSER portals die).
                    let mut consumers: Vec<String> = Vec::new();
                    match state.nvmeof.list().await {
                        Ok(subsystems) => {
                            for s in subsystems {
                                if s.ports.iter().any(|port| port.transport == "rdma") {
                                    consumers.push(format!("NVMe-oF subsystem '{}'", s.nqn));
                                }
                            }
                        }
                        Err(error) => {
                            return Some(err(
                                req,
                                format!(
                                    "cannot safely disable RDMA because NVMe-oF state failed to load: {error}"
                                ),
                            ));
                        }
                    }
                    match state.iscsi.list().await {
                        Ok(targets) => {
                            for t in targets {
                                if t.portals.iter().any(|portal| portal.iser) {
                                    consumers
                                        .push(format!("iSCSI target '{}' (iSER portal)", t.iqn));
                                }
                            }
                        }
                        Err(error) => {
                            return Some(err(
                                req,
                                format!(
                                    "cannot safely disable RDMA because iSCSI state failed to load: {error}"
                                ),
                            ));
                        }
                    }
                    if !consumers.is_empty() {
                        return Some(err(
                            req,
                            format!(
                                "cannot disable RDMA while these still use it: {} — remove the RDMA ports/portals first",
                                consumers.join(", ")
                            ),
                        ));
                    }
                }
                match nasty_system::rdma::set_enabled(p.enabled).await {
                    Ok(status) => {
                        let firewall_result = if p.enabled {
                            state.firewall.open_rdma().await
                        } else {
                            state.firewall.close_rdma().await
                        };
                        match firewall_result {
                            Ok(()) => ok(req, status),
                            Err(e) => err(
                                req,
                                format!("RDMA setting changed but firewall update failed: {e}"),
                            ),
                        }
                    }
                    Err(e) => err(req, e),
                }
            }
            Err(e) => err(req, e.to_string()),
        },
        "system.passthrough.get" => ok(req, nasty_system::passthrough::load().await),
        "system.passthrough.update" => {
            match parse_params::<nasty_system::passthrough::PassthroughUpdate>(req) {
                Ok(p) => {
                    let mgmt = match session.client_ip.as_deref() {
                        Some(peer) => nasty_system::network::mgmt_iface_for_peer(peer).await,
                        None => None,
                    };
                    match nasty_system::passthrough::save_and_apply(p, mgmt.as_deref()).await {
                        Ok(cfg) => ok(req, cfg),
                        Err(e) => err(req, e),
                    }
                }
                Err(e) => invalid(req, e),
            }
        }
        "system.guest_tools.status" => ok(req, nasty_system::guest_tools::status().await),
        "system.guest_tools.set" => {
            match parse_params::<nasty_system::guest_tools::GuestToolsUpdate>(req) {
                Ok(u) => match nasty_system::guest_tools::set_and_apply(u).await {
                    Ok(s) => ok(req, s),
                    Err(e) => err(req, e),
                },
                Err(e) => invalid(req, e),
            }
        }
        "system.stats" => match fetch_metrics_json::<nasty_system::SystemStats>(
            &state.metrics_client,
            "/api/stats",
        )
        .await
        {
            Ok(v) => ok(req, v),
            Err(e) => err(req, e),
        },
        "system.logs" => {
            if let Some(response) = require_root_equivalent(req, session, "system_journal_read") {
                return Some(response);
            }
            let unit = str_param(req, "unit").unwrap_or("nasty-engine");
            let lines: u32 = req
                .params
                .as_ref()
                .and_then(|p| p.get("lines"))
                .and_then(|v| v.as_u64())
                .unwrap_or(100) as u32;
            let grep = req
                .params
                .as_ref()
                .and_then(|p| p.get("grep"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let lines_str = lines.to_string();
            let mut args = vec![
                "-u",
                unit,
                "-n",
                lines_str.as_str(),
                "--no-pager",
                "--output",
                "short-iso",
            ];
            if let Some(ref g) = grep {
                args.push("--grep");
                args.push(g.as_str());
            }
            let output = tokio::process::Command::new("journalctl")
                .args(&args)
                .output()
                .await;
            match output {
                Ok(o) if o.status.success() => ok(
                    req,
                    nasty_backup::redact_url_credentials(&String::from_utf8_lossy(&o.stdout)),
                ),
                Ok(o) => err(
                    req,
                    format!("journalctl: {}", String::from_utf8_lossy(&o.stderr).trim()),
                ),
                Err(e) => err(req, format!("journalctl: {e}")),
            }
        }
        "system.logs.units" => {
            // Return list of interesting systemd units
            let units = vec![
                "nasty-engine",
                "nasty-metrics",
                "caddy",
                "nfs-server",
                "samba-smbd",
                "samba-nmbd",
                "docker",
                "sshd",
                "avahi-daemon",
                "smartd",
                "nut-driver",
                "nut-server",
                "nut-monitor",
            ];
            let mut available = Vec::new();
            for unit in units {
                let svc = format!("{unit}.service");
                let exists = tokio::process::Command::new("systemctl")
                    .args(["cat", &svc])
                    .output()
                    .await
                    .map(|o| o.status.success())
                    .unwrap_or(false);
                if exists {
                    available.push(unit);
                }
            }
            ok(req, available)
        }
        "system.ssh.status" => {
            // Report what sshd actually enforces, not what the override file
            // asks for: a value earlier in sshd_config wins over the Include.
            let effective = nasty_common::cmd::run_ok("sshd", &["-T"]).await;
            let password_auth = match effective.as_deref().map(sshd_accepts_passwords) {
                Ok(Some(accepts)) => accepts,
                other => {
                    tracing::warn!(
                        "sshd -T unavailable ({other:?}); reporting override file instead"
                    );
                    std::fs::read_to_string("/var/lib/nasty/sshd_override.conf")
                        .unwrap_or_default()
                        .contains("yes")
                }
            };
            let keys = std::fs::read_to_string("/root/.ssh/authorized_keys")
                .unwrap_or_default()
                .lines()
                .filter(|l| !l.trim().is_empty() && !l.trim().starts_with('#'))
                .map(|l| l.to_string())
                .collect::<Vec<_>>();
            ok(
                req,
                serde_json::json!({
                    "password_auth": password_auth,
                    "keys": keys,
                }),
            )
        }
        "system.ssh.add_key" => {
            let key = match require_str(req, "key") {
                Ok(k) => k.trim().to_string(),
                Err(r) => return Some(r),
            };
            if let Err(e) = validate_ssh_public_key(&key).await {
                return Some(err(req, e));
            }
            if let Err(e) = tokio::fs::create_dir_all("/root/.ssh").await {
                tracing::warn!("create_dir_all(/root/.ssh) failed: {e}");
            }
            let mut existing = tokio::fs::read_to_string("/root/.ssh/authorized_keys")
                .await
                .unwrap_or_default();
            if !existing.contains(&key) {
                if !existing.ends_with('\n') && !existing.is_empty() {
                    existing.push('\n');
                }
                existing.push_str(&key);
                existing.push('\n');
                if let Err(e) = tokio::fs::write("/root/.ssh/authorized_keys", &existing).await {
                    return Some(err(req, format!("write authorized_keys: {e}")));
                }
                // Set permissions. `try_run` logs failures so a chmod
                // that silently doesn't take effect (and would later
                // cause sshd to refuse the key) shows up in the journal.
                nasty_common::cmd::try_run("chmod", &["600", "/root/.ssh/authorized_keys"]).await;
                nasty_common::cmd::try_run("chmod", &["700", "/root/.ssh"]).await;
            }
            ok(req, "Key added")
        }
        "system.ssh.remove_key" => {
            let key = match require_str(req, "key") {
                Ok(k) => k.trim().to_string(),
                Err(r) => return Some(r),
            };
            let content = tokio::fs::read_to_string("/root/.ssh/authorized_keys")
                .await
                .unwrap_or_default();
            let filtered: String = content
                .lines()
                .filter(|l| l.trim() != key)
                .map(|l| format!("{l}\n"))
                .collect();
            if let Err(e) = tokio::fs::write("/root/.ssh/authorized_keys", &filtered).await {
                return Some(err(req, format!("write authorized_keys: {e}")));
            }
            ok(req, "Key removed")
        }
        "system.ssh.set_password_auth" => {
            let enabled = req
                .params
                .as_ref()
                .and_then(|p| p.get("enabled"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            // Check that at least one key exists before disabling password auth
            if !enabled {
                let keys = tokio::fs::read_to_string("/root/.ssh/authorized_keys")
                    .await
                    .unwrap_or_default();
                let key_count = keys
                    .lines()
                    .filter(|l| !l.trim().is_empty() && !l.trim().starts_with('#'))
                    .count();
                if key_count == 0 {
                    return Some(err(
                        req,
                        "Cannot disable password authentication without at least one SSH key — you would be locked out",
                    ));
                }
            }
            // Write sshd override file and reload — takes effect immediately
            // and survives reboots + rebuilds (NixOS sshd_config includes this file)
            let val = if enabled { "yes" } else { "no" };
            if let Err(e) = tokio::fs::write(
                "/var/lib/nasty/sshd_override.conf",
                format!("PasswordAuthentication {val}\n"),
            )
            .await
            {
                tracing::warn!("Failed to write sshd override: {e}");
            }
            nasty_common::cmd::try_run("systemctl", &["reload", "sshd"]).await;
            ok(
                req,
                format!(
                    "Password authentication {}",
                    if enabled { "enabled" } else { "disabled" }
                ),
            )
        }
        "system.network.get" => {
            let mgmt = match session.client_ip.as_deref() {
                Some(peer) => nasty_system::network::mgmt_iface_for_peer(peer).await,
                None => None,
            };
            ok(req, state.network.get(mgmt).await)
        }
        "system.network.update" => {
            match parse_params::<nasty_system::network::UpdateRequest>(req) {
                Ok(p) => {
                    // Resolve the management iface from the calling client's
                    // socket so the risk classifier knows what would
                    // disconnect the user.
                    let mgmt = match session.client_ip.as_deref() {
                        Some(peer) => nasty_system::network::mgmt_iface_for_peer(peer).await,
                        None => None,
                    };
                    match state.network.update(p, mgmt).await {
                        Ok(resp) => ok(req, resp),
                        Err(e) => err(req, e),
                    }
                }
                Err(e) => invalid(req, e),
            }
        }
        "system.network.confirm" => {
            match parse_params::<nasty_system::network::ConfirmRequest>(req) {
                Ok(p) => match state.network.confirm(&p.txn_id).await {
                    Ok(()) => ok(req, "ok"),
                    Err(e) => err(req, e),
                },
                Err(e) => invalid(req, e),
            }
        }
        "system.network.pending" => ok(req, state.network.pending().await),
        "system.network.nm_preview" => match state.network.nm_preview().await {
            Ok(diff) => ok(req, diff),
            Err(e) => err(req, e),
        },
        "system.network.nm_apply" => match state.network.nm_apply().await {
            Ok(outcome) => ok(req, outcome),
            Err(e) => err(req, e),
        },
        "system.metrics.prometheus" => {
            let url = format!("{}/metrics", crate::METRICS_BASE);
            match state.metrics_client.get(&url).send().await {
                Ok(resp) => match resp.text().await {
                    Ok(text) => ok(req, text),
                    Err(e) => err(req, format!("metrics read error: {e}")),
                },
                Err(e) => err(req, format!("metrics service unavailable: {e}")),
            }
        }
        "system.metrics.history" => {
            let kind = str_param(req, "kind").unwrap_or("net");
            let name = str_param(req, "name");
            let range = str_param(req, "range").unwrap_or("5m");
            let offset = req
                .params
                .as_ref()
                .and_then(|p| p.get("offset"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
                .max(0);
            let mut url = format!(
                "{}/api/history?kind={kind}&range={range}&offset={offset}",
                crate::METRICS_BASE
            );
            if let Some(n) = name {
                url.push_str(&format!("&name={n}"));
            }
            match state
                .metrics_client
                .get(&url)
                .send()
                .await
                .and_then(|r| r.error_for_status())
            {
                Ok(resp) => match resp
                    .json::<Vec<nasty_common::metrics_types::ResourceHistory>>()
                    .await
                {
                    Ok(v) => ok(req, v),
                    Err(e) => err(req, format!("metrics parse error: {e}")),
                },
                Err(e) => err(req, format!("metrics service error: {e}")),
            }
        }
        "system.disks" => {
            if state
                .protocols
                .is_enabled(nasty_system::protocol::Protocol::Smart)
                .await
            {
                match fetch_metrics_json::<Vec<nasty_system::DiskHealth>>(
                    &state.metrics_client,
                    "/api/disks",
                )
                .await
                {
                    Ok(v) => ok(req, v),
                    Err(e) => err(req, e),
                }
            } else {
                ok(req, Vec::<nasty_system::DiskHealth>::new())
            }
        }
        "system.disk.locate" => {
            if let Some(denied) =
                require_unscoped_mutation(req, session, "enclosure locate LEDs are host hardware")
            {
                return Some(denied);
            }
            match parse_params::<nasty_common::enclosure::LocateRequest>(req) {
                Ok(p) => match locate_bay(p).await {
                    Ok(()) => ok(req, "ok"),
                    Err(e) => err(req, e),
                },
                Err(e) => invalid(req, e),
            }
        }
        "system.diagnostics.report" => {
            if !diagnostics_access(session) {
                return Some(err(req, "Permission denied"));
            }
            ok(req, crate::diagnostics::report(state).await)
        }
        "system.diagnostics.capture" => {
            if !diagnostics_access(session) {
                return Some(err(req, "Permission denied"));
            }
            match req
                .params
                .as_ref()
                .and_then(|p| p.get("enabled"))
                .and_then(|v| v.as_bool())
            {
                Some(enabled) => {
                    nasty_common::diagnostics::detailed(enabled);
                    ok(req, serde_json::json!({"enabled": enabled}))
                }
                None => Response::error(
                    req.id.clone(),
                    ErrorCode::InvalidParams,
                    "enabled must be a boolean",
                ),
            }
        }
        "system.diagnostics.capture_reboot" => {
            if !diagnostics_access(session) {
                return Some(err(req, "Permission denied"));
            }
            match req
                .params
                .as_ref()
                .and_then(|p| p.get("enabled"))
                .and_then(|v| v.as_bool())
            {
                Some(enabled) => match crate::diagnostics::persistence::capture(
                    enabled,
                    if enabled {
                        Some(crate::diagnostics::current_report(state).await)
                    } else {
                        None
                    },
                )
                .await
                {
                    Ok(()) => ok(req, serde_json::json!({"enabled": enabled})),
                    Err(_) => err(req, "Could not save diagnostic capture configuration"),
                },
                None => Response::error(
                    req.id.clone(),
                    ErrorCode::InvalidParams,
                    "enabled must be a boolean",
                ),
            }
        }
        "system.diagnostics.clear" => {
            if !diagnostics_access(session) {
                return Some(err(req, "Permission denied"));
            }
            if crate::diagnostics::persistence::clear().await.is_err() {
                return Some(err(req, "Could not clear retained diagnostics"));
            }
            nasty_common::diagnostics::detailed(false);
            nasty_common::diagnostics::clear();
            ok(req, serde_json::json!({"cleared": true}))
        }
        "system.webui.get" => ok(req, state.webui.get().await),
        "system.webui.update" => match parse_params::<nasty_system::webui::ListenerPorts>(req) {
            Ok(p) => match state.webui.update(p, &state.firewall).await {
                Ok(v) => ok(req, v),
                Err(e) => err(req, e),
            },
            Err(e) => invalid(req, e),
        },
        "system.webui.confirm" => match require_str(req, "txn_id") {
            Ok(id) => match state.webui.confirm(id).await {
                Ok(v) => ok(req, v),
                Err(e) => err(req, e),
            },
            Err(e) => e,
        },
        "system.webui.rollback" => match state.webui.rollback(&state.firewall).await {
            Ok(v) => ok(req, v),
            Err(e) => err(req, e),
        },
        "system.settings.timezones" => match nasty_system::settings::list_timezones().await {
            Ok(v) => ok(req, v),
            Err(e) => err(req, e),
        },
        "system.settings.get" => ok(
            req,
            nasty_system::settings::redact_settings_secrets(state.settings.get().await),
        ),
        "system.settings.update" => {
            match parse_params::<nasty_system::settings::SettingsUpdate>(req) {
                Ok(p) => match p.files_domain.as_deref() {
                    Some(files_domain) => {
                        let _reservation =
                            crate::ingress_conflict::lock_hostname_reservations().await;
                        match crate::ingress_conflict::ensure_files_domain_available(
                            state,
                            files_domain,
                        )
                        .await
                        {
                            Ok(()) => match state.settings.update(p).await {
                                Ok(v) => {
                                    ok(req, nasty_system::settings::redact_settings_secrets(v))
                                }
                                Err(e) => err(req, e),
                            },
                            Err(e) => err(req, e),
                        }
                    }
                    None => match state.settings.update(p).await {
                        Ok(v) => ok(req, nasty_system::settings::redact_settings_secrets(v)),
                        Err(e) => err(req, e),
                    },
                },
                Err(e) => invalid(req, e),
            }
        }
        "system.acme.status" => ok(req, nasty_system::settings::get_acme_status()),
        "system.acme.reset" => {
            nasty_system::settings::reset_acme_status();
            ok(req, "ok")
        }
        "system.acme.retry" => match nasty_system::settings::retry_acme().await {
            Ok(()) => ok(req, "ok"),
            Err(e) => err(req, e),
        },
        // Per-host TLS automation status. Returns one entry per
        // managed hostname Caddy is tracking (from
        // `apps.tls.certificates.automate`), with state =
        // active / issuing / failed / pending and the latest log
        // message attached. Used by the /tls page's "Managed
        // certificates" section so the operator can see why a cert
        // is stuck instead of staring at an indefinite "pending".
        "system.tls.host_statuses" => {
            ok(req, nasty_system::settings::list_host_tls_statuses().await)
        }
        // Caddy's internal-CA root cert (PEM). The WebUI surfaces this
        // as a download so operators can import it into their OS or
        // browser trust store and stop getting fresh "untrusted cert"
        // warnings for every NASty box served via `tls internal`.
        // None ⇒ Caddy hasn't bootstrapped the CA yet (fresh box or
        // not running); return the engine-level error string so the
        // WebUI can render a clear "try again in a moment" message.
        "system.tls.local_ca_root" => {
            match nasty_system::settings::read_caddy_local_ca_root().await {
                Some(pem) => ok(req, pem),
                None => err(
                    req,
                    "Caddy local-CA root not available yet \
                 (Caddy may still be starting up). Try again in a moment."
                        .to_string(),
                ),
            }
        }
        "system.tuning.get" => ok(req, state.tuning.get().await),
        "system.tuning.update" => match parse_params(req) {
            Ok(p) => match state.tuning.update(p).await {
                Ok(v) => ok(req, v),
                Err(e) => err(req, e),
            },
            Err(e) => invalid(req, e),
        },
        "system.nut.config.get" => ok(req, state.nut.get_config().await.redacted()),
        "system.nut.apply_status" => ok(req, state.nut.apply_status().await),
        "system.nut.config.update" => match parse_params(req) {
            Ok(p) => match state.nut.update_config(p).await {
                Ok(v) => ok(req, v.redacted()),
                Err(e) => err(req, e),
            },
            Err(e) => invalid(req, e),
        },
        "system.nut.status" => ok(req, state.nut.status().await),
        "system.watchdog.config.get" => ok(req, state.watchdog.get_config().await),
        "system.watchdog.config.update" => {
            if let Some(response) = require_root_equivalent(req, session, "watchdog_reboot_policy")
            {
                response
            } else {
                match parse_params(req) {
                    Ok(p) => match state.watchdog.update_config(p).await {
                        Ok(v) => ok(req, v),
                        Err(e) => err(req, e),
                    },
                    Err(e) => invalid(req, e),
                }
            }
        }
        "system.tailscale.get" => ok(req, state.tailscale.get().await),
        "system.tailscale.set_accept_routes" => {
            match parse_params::<nasty_system::tailscale::TailscaleRoutesRequest>(req) {
                Ok(p) => match state.tailscale.set_accept_routes(p.accept_routes).await {
                    Ok(v) => ok(req, v),
                    Err(e) => err(req, e),
                },
                Err(e) => invalid(req, e),
            }
        }
        "system.tailscale.connect" => match parse_params(req) {
            Ok(p) => match state.tailscale.connect(p).await {
                Ok(v) => {
                    // Sync NVMe-oF ports for the new Tailscale IP.
                    // ensure_tailscale_ports() logs per-subsystem
                    // failures internally with warn!; the observer
                    // here logs the spawn-panic case so a missed
                    // port-sync isn't completely silent.
                    if let Some(ref ip) = v.ip {
                        let nvmeof = state.nvmeof.clone();
                        let block_share_mutation = state.block_share_mutation.clone();
                        let ip = ip.clone();
                        let h = tokio::spawn(async move {
                            let _guard = block_share_mutation.lock().await;
                            nvmeof.ensure_tailscale_ports(&ip).await;
                        });
                        tokio::spawn(async move {
                            if let Err(e) = h.await {
                                tracing::warn!(
                                    "tailscale-connect: ensure_tailscale_ports task panicked / cancelled: {e}"
                                );
                            }
                        });
                    }
                    ok(req, v)
                }
                Err(e) => err(req, e),
            },
            Err(e) => invalid(req, e),
        },
        "system.tailscale.disconnect" => match state.tailscale.disconnect().await {
            Ok(v) => {
                // Clean up NVMe-oF ports that were on the Tailscale IP
                // (Tailscale IPs are in the 100.x.y.z range)
                let nvmeof = state.nvmeof.clone();
                let block_share_mutation = state.block_share_mutation.clone();
                tokio::spawn(async move {
                    let _guard = block_share_mutation.lock().await;
                    let subsystems = match nvmeof.list().await {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::warn!(
                                "tailscale-disconnect cleanup: nvmeof.list() failed, \
                                 leaving any 100.x ports orphaned: {e}"
                            );
                            return;
                        }
                    };
                    for subsys in &subsystems {
                        for port in &subsys.ports {
                            if port.addr.starts_with("100.") {
                                nvmeof.remove_ports_for_ip(&port.addr).await;
                                return; // All Tailscale ports share the same IP
                            }
                        }
                    }
                });
                ok(req, v)
            }
            Err(e) => err(req, e),
        },
        "system.update.version" => ok(req, state.updates.version().await),
        "system.update.check" => match state.updates.check().await {
            Ok(v) => ok(req, v),
            Err(e) => err(req, e),
        },
        "system.update.check_cached" => match state.updates.check_cached().await {
            Ok(v) => ok(req, v),
            Err(e) => err(req, e),
        },
        "system.update.apply" => match state.updates.apply().await {
            Ok(()) => {
                state.system.invalidate_bcachefs_cache().await;
                ok(req, "ok")
            }
            Err(e) => err(req, e),
        },
        "system.update.rollback" => match state.updates.rollback().await {
            Ok(()) => {
                state.system.invalidate_bcachefs_cache().await;
                ok(req, "ok")
            }
            Err(e) => err(req, e),
        },
        "system.update.status" => ok(req, state.updates.status().await),
        "system.version.get" => match state.updates.version_info().await {
            Ok(v) => ok(req, v),
            Err(e) => err(req, e),
        },
        "system.version.tagged_release_notice" => {
            match state.updates.version_tagged_release_status().await {
                Ok(v) => ok(req, v),
                Err(e) => err(req, e),
            }
        }
        "system.version.upgrade_tagged_release" => {
            match state.updates.upgrade_tagged_release().await {
                Ok(()) => {
                    state.system.invalidate_bcachefs_cache().await;
                    ok(req, serde_json::json!({"status": "started"}))
                }
                Err(e) => err(req, e),
            }
        }
        "system.version.switch" => {
            match parse_params::<nasty_system::update::VersionSwitchRequest>(req) {
                Ok(p) => match state.updates.version_switch(p).await {
                    Ok(()) => {
                        state.system.invalidate_bcachefs_cache().await;
                        ok(req, serde_json::json!({"status": "started"}))
                    }
                    Err(e) => err(req, e),
                },
                Err(e) => invalid(req, e),
            }
        }
        "system.update.channel.get" => ok(req, state.updates.get_channel().await),
        "system.update.build_dir.get" => ok(req, state.updates.get_update_build_dir().await),
        "system.update.build_dir.set" => match parse_params::<serde_json::Value>(req) {
            Ok(p) => {
                let path = p
                    .get("path")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                match state.updates.set_update_build_dir(path).await {
                    Ok(v) => ok(req, v),
                    Err(e) => err(req, e),
                }
            }
            Err(e) => invalid(req, e),
        },
        "firmware.available" => ok(req, state.firmware.is_available().await),
        "firmware.constraints" => ok(req, state.firmware.constraints().await),
        "firmware.devices" => ok(req, state.firmware.list_devices().await),
        "firmware.check" => {
            if let Some(response) =
                require_root_equivalent(req, session, "firmware_metadata_refresh")
            {
                return Some(response);
            }
            ok(req, state.firmware.check_updates().await)
        }
        "firmware.update" => {
            if let Some(response) = require_root_equivalent(req, session, "firmware_flash") {
                return Some(response);
            }
            match require_str(req, "device_id") {
                Ok(id) => ok(req, state.firmware.update_device(id).await),
                Err(r) => r,
            }
        }
        "system.update.channel.set" => match require_str(req, "channel") {
            Ok(ch) => match ch.parse::<nasty_system::update::ReleaseChannel>() {
                Ok(channel) => match state.updates.set_channel(channel).await {
                    Ok(c) => ok(req, c),
                    Err(e) => err(req, e),
                },
                Err(e) => invalid(req, e),
            },
            Err(r) => r,
        },
        "system.reboot_required" => ok(req, state.updates.reboot_required().await),
        "system.log.level" => {
            // Return the live filter so the WebUI's Log Level input can be
            // pre-populated with what's actually running. Without this the
            // input stays empty and shows a placeholder, which an operator
            // reasonably mistakes for the current value — and "Normal"
            // looks like it does something even when the running filter is
            // already the Normal preset.
            //
            // `with_current` returns Err only if the parent dispatcher has
            // been dropped — never happens in our lifecycle (the reload
            // handle outlives the dispatcher for the entire engine run),
            // so the Err arm is a safety surface, not an expected path.
            match state.log_reload.with_current(|f| f.to_string()) {
                Ok(s) => ok(req, s),
                Err(e) => err(req, format!("failed to read current filter: {e}")),
            }
        }
        "system.log.set_level" => {
            #[derive(Deserialize)]
            struct P {
                filter: String,
            }
            match parse_params::<P>(req) {
                Ok(p) => match tracing_subscriber::EnvFilter::try_new(&p.filter) {
                    Ok(new_filter) => match state.log_reload.reload(new_filter) {
                        Ok(()) => {
                            tracing::info!("Log filter changed to: {}", p.filter);
                            ok(req, "ok")
                        }
                        Err(e) => err(req, format!("failed to reload filter: {e}")),
                    },
                    Err(e) => err(req, format!("invalid filter: {e}")),
                },
                Err(e) => invalid(req, e),
            }
        }
        "system.generations.list" => match state.updates.list_generations().await {
            Ok(v) => ok(req, v),
            Err(e) => err(req, e),
        },
        "system.generations.switch" => {
            #[derive(Deserialize)]
            struct P {
                generation: u64,
            }
            match parse_params::<P>(req) {
                Ok(p) => match state.updates.switch_generation(p.generation).await {
                    Ok(()) => {
                        state.system.invalidate_bcachefs_cache().await;
                        ok(req, serde_json::json!({"status": "started"}))
                    }
                    Err(e) => err(req, e),
                },
                Err(e) => invalid(req, e),
            }
        }
        "system.generations.label" => {
            #[derive(Deserialize)]
            struct P {
                generation: u64,
                label: Option<String>,
            }
            match parse_params::<P>(req) {
                Ok(p) => match state.updates.label_generation(p.generation, p.label).await {
                    Ok(()) => ok(req, "ok"),
                    Err(e) => err(req, e),
                },
                Err(e) => invalid(req, e),
            }
        }
        "system.generations.delete" => {
            #[derive(Deserialize)]
            struct P {
                generation: u64,
            }
            match parse_params::<P>(req) {
                Ok(p) => match state.updates.delete_generation(p.generation).await {
                    Ok(()) => ok(req, "ok"),
                    Err(e) => err(req, e),
                },
                Err(e) => invalid(req, e),
            }
        }
        "system.maintenance.enter" => {
            if let Some(response) = require_root_equivalent(req, session, "storage_maintenance") {
                response
            } else {
                match state.updates.enter_maintenance().await {
                    Ok(()) => ok(req, "ok"),
                    Err(e) => err(req, e),
                }
            }
        }
        "system.reboot" => match state.updates.reboot().await {
            Ok(()) => ok(req, "ok"),
            Err(e) => err(req, e),
        },
        "system.shutdown" => match state.updates.shutdown().await {
            Ok(()) => ok(req, "ok"),
            Err(e) => err(req, e),
        },
        "system.firewall.status" => ok(req, state.firewall.status().await),
        "system.firewall.restrict" => {
            let service = match require_str(req, "service") {
                Ok(s) => s.to_string(),
                Err(r) => return Some(r),
            };
            let sources: Vec<String> = req
                .params
                .as_ref()
                .and_then(|p| p.get("sources"))
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let interfaces: Vec<String> = req
                .params
                .as_ref()
                .and_then(|p| p.get("interfaces"))
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            match state
                .firewall
                .set_restriction(&service, sources, interfaces)
                .await
            {
                Ok(()) => ok(req, "ok"),
                Err(e) => err(req, e),
            }
        }
        "system.firewall.custom.add" => {
            match parse_params::<nasty_system::firewall::CustomRuleInput>(req) {
                Ok(input) => match state.firewall.add_custom_rule(input).await {
                    Ok(rule) => {
                        let warnings =
                            docker_overlap_warnings(&rule, &published_ports(state).await);
                        ok(
                            req,
                            serde_json::json!({ "rule": rule, "warnings": warnings }),
                        )
                    }
                    Err(e) => err(req, e),
                },
                Err(e) => err(req, e),
            }
        }
        "system.firewall.custom.update" => match parse_params::<CustomRuleUpdateParams>(req) {
            Ok(p) => match state.firewall.update_custom_rule(&p.id, p.input).await {
                Ok(rule) => {
                    let warnings = docker_overlap_warnings(&rule, &published_ports(state).await);
                    ok(
                        req,
                        serde_json::json!({ "rule": rule, "warnings": warnings }),
                    )
                }
                Err(e) => err(req, e),
            },
            Err(e) => err(req, e),
        },
        "system.firewall.custom.remove" => match require_str(req, "id") {
            Ok(id) => match state.firewall.remove_custom_rule(id).await {
                Ok(()) => ok(req, "ok"),
                Err(e) => err(req, e),
            },
            Err(r) => r,
        },
        _ => return None,
    })
}

fn system_inventory_access_error(method: &str, session: &Session) -> Option<&'static str> {
    let scoped = session.filesystem.is_some() || session.owner.is_some();
    ((method == "system.status" && scoped)
        || (method == "system.operations.list" && session.owner.is_some()))
    .then_some("access denied: scoped credentials cannot read global system inventory")
}

/// Locate requests per bay, so a timer only turns off the LED it lit: a
/// later request (another 30 seconds, or an explicit off) supersedes it.
static LOCATE_GENERATIONS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(String, String), u64>>,
> = std::sync::LazyLock::new(Default::default);

fn next_locate_generation(bay: &(String, String)) -> u64 {
    let mut generations = LOCATE_GENERATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let generation = generations.entry(bay.clone()).or_default();
    *generation += 1;
    *generation
}

fn is_current_locate(bay: &(String, String), generation: u64) -> bool {
    LOCATE_GENERATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(bay)
        == Some(&generation)
}

/// Write the bay's sysfs `locate` attribute. The kernel turns that write
/// into an SES diagnostic page sent to the enclosure, so it runs off the
/// async workers.
async fn write_locate(bay: (String, String), on: bool) -> Result<(), String> {
    let (enclosure_id, component) = bay;
    tokio::task::spawn_blocking(move || {
        nasty_common::enclosure::set_locate(
            std::path::Path::new(nasty_common::enclosure::SYSFS_ENCLOSURE_ROOT),
            &enclosure_id,
            &component,
            on,
        )
    })
    .await
    .map_err(|e| format!("locate task failed: {e}"))?
}

async fn locate_bay(p: nasty_common::enclosure::LocateRequest) -> Result<(), String> {
    let bay = (p.enclosure_id, p.component);
    let generation = next_locate_generation(&bay);
    let state = if p.enabled { "on" } else { "off" };
    if let Err(e) = write_locate(bay.clone(), p.enabled).await {
        tracing::warn!(
            "locate LED {state} for enclosure {} bay {}: {e}",
            bay.0,
            bay.1
        );
        return Err(e);
    }
    tracing::info!("locate LED {state} for enclosure {} bay {}", bay.0, bay.1);
    if p.enabled {
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(
                nasty_common::enclosure::LOCATE_SECONDS,
            ))
            .await;
            if !is_current_locate(&bay, generation) {
                return;
            }
            match write_locate(bay.clone(), false).await {
                Ok(()) => tracing::info!(
                    "locate LED off after {}s for enclosure {} bay {}",
                    nasty_common::enclosure::LOCATE_SECONDS,
                    bay.0,
                    bay.1
                ),
                Err(e) => tracing::warn!(
                    "locate LED auto-off for enclosure {} bay {}: {e}",
                    bay.0,
                    bay.1
                ),
            }
        });
    }
    Ok(())
}

fn diagnostics_access(session: &Session) -> bool {
    session.role == Role::Admin && session.filesystem.is_none() && session.owner.is_none()
}

/// Running WebUI copies as (filesystem, job id, percent, detail). Neither
/// names a path: the status band is shared by every signed-in user. The job
/// id keeps two copies to one filesystem apart.
fn running_copies(state: &AppState) -> Vec<(String, String, Option<f32>, String)> {
    state
        .jobs
        .list()
        .into_iter()
        .filter(|j| {
            j.kind == crate::FILES_COPY_JOB && j.state == nasty_common::jobs::JobState::Running
        })
        .map(|j| {
            let progress = j.progress.unwrap_or_default();
            let percent = (progress.bytes_total > 0)
                .then(|| (progress.bytes_done as f64 / progress.bytes_total as f64 * 100.0) as f32);
            let detail = format!(
                "Copying files to {} — {} of {}",
                j.filesystem,
                human_bytes(progress.bytes_done),
                human_bytes(progress.bytes_total)
            );
            (j.filesystem, j.id, percent, detail)
        })
        .collect()
}

fn filesystem_visible(name: &str, filter: Option<&str>) -> bool {
    filter.is_none_or(|filter| name == filter)
}

/// Aggregate the sidebar status band (#528): current alert counts (reusing the
/// shared alert evaluation) plus a scan of every filesystem for in-progress
/// array operations (device evacuation, running scrub, active reconcile).
async fn build_system_status(state: &AppState) -> (nasty_system::SystemStatus, u64) {
    use nasty_system::alerts::AlertSeverity;

    // Alert side: reuse the canonical evaluation, then split by severity.
    let (alerts, alert_revision) = super::evaluate_active_alerts(state).await;
    let mut critical_count = 0u32;
    let mut warning_count = 0u32;
    let mut top_critical: Option<String> = None;
    let mut top_warning: Option<String> = None;
    for a in alerts.iter().filter(|alert| !alert.acknowledged) {
        match a.severity {
            AlertSeverity::Critical => {
                critical_count += 1;
                top_critical.get_or_insert_with(|| a.message.clone());
            }
            AlertSeverity::Warning => {
                warning_count += 1;
                top_warning.get_or_insert_with(|| a.message.clone());
            }
        }
    }

    // Operation side: scan filesystems for what's actively running.
    let mut operations: Vec<nasty_system::ActiveOperation> = Vec::new();
    if let Ok(filesystems) = state.filesystems.list().await {
        for fs in &filesystems {
            // Device evacuation — bcachefs sets the member state to
            // "evacuating" while data drains off it.
            for dev in &fs.devices {
                if dev.state.as_deref() == Some("evacuating") {
                    let short = dev.path.rsplit('/').next().unwrap_or(&dev.path);
                    let removing = state
                        .jobs
                        .running(super::fs::DEVICE_REMOVE_JOB, &dev.path)
                        .is_some();
                    if !removing && evacuation_drained(dev.has_data.as_deref()) {
                        continue;
                    }
                    operations.push(nasty_system::ActiveOperation {
                        kind: if removing { "remove" } else { "evacuate" }.to_string(),
                        fs: fs.name.clone(),
                        target: Some(dev.path.clone()),
                        progress_percent: None,
                        detail: if removing {
                            format!("Removing {short}")
                        } else {
                            format!("Evacuating {short}")
                        },
                    });
                }
            }
            // Running scrub.
            if let Ok(scrub) = state.filesystems.scrub_status(&fs.name).await
                && scrub.running
            {
                let detail = match scrub.progress_percent {
                    Some(p) => format!("Scrubbing {} ({:.0}%)", fs.name, p),
                    None => format!("Scrubbing {}", fs.name),
                };
                operations.push(nasty_system::ActiveOperation {
                    kind: "scrub".to_string(),
                    fs: fs.name.clone(),
                    target: None,
                    progress_percent: scrub.progress_percent,
                    detail,
                });
            }
            // Reconcile actively working (vs idle/waiting).
            if let Ok(rec) = state.filesystems.reconcile_status(&fs.name).await
                && nasty_system::alerts::parse_reconcile_sample(&rec.raw).active
            {
                operations.push(nasty_system::ActiveOperation {
                    kind: "reconcile".to_string(),
                    fs: fs.name.clone(),
                    target: None,
                    progress_percent: None,
                    detail: format!("Reconcile running on {}", fs.name),
                });
            }
        }
    }

    for (fs, id, progress_percent, detail) in running_copies(state) {
        operations.push(nasty_system::ActiveOperation {
            kind: "copy".to_string(),
            fs,
            target: Some(id),
            progress_percent,
            detail,
        });
    }

    (
        nasty_system::SystemStatus::from_parts(
            critical_count,
            warning_count,
            top_critical,
            top_warning,
            operations,
        ),
        alert_revision,
    )
}

/// Read `/etc/nixos/custom.nix` for the read-only WebUI view. A missing file is
/// the normal "not created yet" state; other I/O failures remain visible.
async fn custom_config_get() -> std::io::Result<nasty_system::CustomConfig> {
    const PATH: &str = "/etc/nixos/custom.nix";
    match tokio::fs::read_to_string(PATH).await {
        Ok(content) => Ok(nasty_system::CustomConfig {
            path: PATH.to_string(),
            exists: true,
            content,
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(nasty_system::CustomConfig {
            path: PATH.to_string(),
            exists: false,
            content: String::new(),
        }),
        Err(e) => Err(e),
    }
}

/// Gather the controllable data operations across all mounted filesystems
/// for the Operations panel (#553): scrub (Cancel when running, Start when
/// idle) and evacuate (Cancel per draining device, or a single idle
/// acknowledgement row when nothing is draining), plus the pausable
/// background jobs reconcile and copygc (Pause/Resume), shown even when
/// idle so they can be toggled.
async fn build_operations(
    state: &AppState,
    filesystem_filter: Option<&str>,
) -> Vec<nasty_system::Operation> {
    let mut ops: Vec<nasty_system::Operation> = Vec::new();
    let Ok(filesystems) = state.filesystems.list().await else {
        return ops;
    };
    let mut any_evacuating = false;
    for fs in &filesystems {
        if !filesystem_visible(&fs.name, filesystem_filter) {
            continue;
        }
        if !fs.mounted {
            continue;
        }
        let scrub_schedule = state
            .scrub_schedules
            .status_for_operation(&fs.name, &fs.uuid)
            .await;
        // Live byte counters from bcachefs's data-move framework (#540) —
        // the reliable signal for "is this actually moving data, and how
        // much" across all four operation kinds, read once per fs.
        let ctxts = state.filesystems.moving_ctxts(&fs.name).await;
        let moved = |kind: &str| {
            ctxts
                .iter()
                .find(|c| c.kind == kind)
                .map(|c| (c.bytes_seen, c.bytes_moved))
        };

        // Running evacuations (bcachefs marks the member "evacuating"). A
        // removal drains the same way, so its row is the removal's.
        let removals: Vec<_> = state
            .jobs
            .list()
            .into_iter()
            .filter(|j| {
                j.kind == super::fs::DEVICE_REMOVE_JOB
                    && j.filesystem == fs.name
                    && j.state == nasty_common::jobs::JobState::Running
            })
            .collect();
        for dev in &fs.devices {
            if dev.state.as_deref() == Some("evacuating") {
                let short = dev.path.rsplit('/').next().unwrap_or(&dev.path);
                let removal = removals.iter().find(|j| j.target == dev.path);
                // bcachefs keeps the member "evacuating" after it drains, so a
                // finished evacuation would otherwise read as running forever.
                let drained = removal.is_none() && evacuation_drained(dev.has_data.as_deref());
                let mut detail = match removal {
                    Some(j) if j.cancel_requested => format!("Cancelling removal of {short}"),
                    Some(_) => format!("Removing {short}"),
                    None if drained => format!("Drained {short}, ready to remove"),
                    None => format!("Draining {short}"),
                };
                if let Some((_, m)) = moved("evacuate").filter(|&(_, m)| m > 0 && !drained) {
                    detail += &format!(" — {} drained", human_bytes(m));
                }
                ops.push(nasty_system::Operation {
                    kind: if removal.is_some() {
                        "remove"
                    } else {
                        "evacuate"
                    }
                    .into(),
                    fs: fs.name.clone(),
                    target: Some(dev.path.clone()),
                    run_id: None,
                    state: if drained { "idle" } else { "running" }.into(),
                    progress_percent: None,
                    last_run_at: None,
                    last_duration_secs: None,
                    last_outcome: None,
                    schedule: None,
                    next_run_at: None,
                    schedule_error: None,
                    detail,
                    control: if removal.is_some_and(|j| j.cancel_requested) {
                        "none".into()
                    } else {
                        "cancel".into()
                    },
                });
                any_evacuating = true;
            }
        }
        // Removals with nothing draining yet, or of a missing member (no
        // data to move): still running, but not cancellable from here.
        for job in removals.iter().filter(|j| {
            !fs.devices
                .iter()
                .any(|d| d.path == j.target && d.state.as_deref() == Some("evacuating"))
        }) {
            ops.push(nasty_system::Operation {
                kind: "remove".into(),
                fs: fs.name.clone(),
                target: Some(job.target.clone()),
                run_id: None,
                state: "running".into(),
                progress_percent: None,
                last_run_at: None,
                last_duration_secs: None,
                last_outcome: None,
                schedule: None,
                next_run_at: None,
                schedule_error: None,
                detail: format!("Removing {}", job.target),
                control: "none".into(),
            });
            any_evacuating = true;
        }
        // Scrub — always shown, running or idle, so the operator can start
        // one from here. Percent stays from the CLI (bcachefs computes it
        // with the replication denominator); moving_ctxts adds a reliable
        // live "scanned" figure on top.
        if let Ok(scrub) = state.filesystems.scrub_status(&fs.name).await {
            if scrub.running {
                let mut detail = match (scrub.cancel_requested, scrub.progress_percent) {
                    (true, _) => "Cancelling".to_string(),
                    (false, Some(p)) => format!("{p:.0}%"),
                    (false, None) => "Scanning".to_string(),
                };
                if !scrub.cancel_requested
                    && let Some((seen, _)) = moved("scrub").filter(|&(s, _)| s > 0)
                {
                    detail += &format!(" — {} scanned", human_bytes(seen));
                }
                ops.push(nasty_system::Operation {
                    kind: "scrub".into(),
                    fs: fs.name.clone(),
                    target: None,
                    run_id: Some(
                        scrub
                            .run_id
                            .clone()
                            .unwrap_or_else(|| format!("legacy:{}", fs.name)),
                    ),
                    state: "running".into(),
                    progress_percent: scrub.progress_percent,
                    last_run_at: scrub.last_run_at,
                    last_duration_secs: scrub.last_duration_secs,
                    last_outcome: scrub_outcome_name(&scrub).map(str::to_string),
                    schedule: scrub_schedule.schedule.clone(),
                    next_run_at: scrub_schedule.next_run_at.clone(),
                    schedule_error: scrub_schedule.schedule_error.clone(),
                    detail,
                    control: if scrub.cancel_requested {
                        "none".into()
                    } else {
                        "cancel".into()
                    },
                });
            } else {
                ops.push(nasty_system::Operation {
                    kind: "scrub".into(),
                    fs: fs.name.clone(),
                    target: None,
                    run_id: None,
                    state: "idle".into(),
                    progress_percent: None,
                    last_run_at: scrub.last_run_at,
                    last_duration_secs: scrub.last_duration_secs,
                    last_outcome: scrub_outcome_name(&scrub).map(str::to_string),
                    schedule: scrub_schedule.schedule.clone(),
                    next_run_at: scrub_schedule.next_run_at.clone(),
                    schedule_error: scrub_schedule.schedule_error.clone(),
                    detail: scrub_idle_detail(&scrub),
                    control: "start".into(),
                });
            }
        }
        // Reconcile — pausable background rebalance. moving_ctxts confirms
        // whether it's actually moving data right now.
        if let Ok(rec) = state.filesystems.reconcile_status(&fs.name).await {
            let bytes = moved("reconcile").map(|(_, m)| m).unwrap_or(0);
            let active = bytes > 0 || nasty_system::alerts::parse_reconcile_sample(&rec.raw).active;
            let (st, ctrl, mut detail) = if !rec.enabled {
                ("paused", "resume", "Paused".to_string())
            } else if active {
                ("active", "pause", "Running".to_string())
            } else {
                ("idle", "pause", "Enabled".to_string())
            };
            if bytes > 0 {
                detail += &format!(" — {} moved", human_bytes(bytes));
            }
            ops.push(nasty_system::Operation {
                kind: "reconcile".into(),
                fs: fs.name.clone(),
                target: None,
                run_id: None,
                state: st.into(),
                progress_percent: None,
                last_run_at: None,
                last_duration_secs: None,
                last_outcome: None,
                schedule: None,
                next_run_at: None,
                schedule_error: None,
                detail,
                control: ctrl.into(),
            });
        }
        // Copygc — pausable; skipped when the kernel doesn't expose it.
        // moving_ctxts gives us real active-vs-idle detection here.
        if let Ok(Some(enabled)) = state.filesystems.copygc_status(&fs.name).await {
            let bytes = moved("copygc").map(|(_, m)| m).unwrap_or(0);
            let (st, ctrl, mut detail) = if !enabled {
                ("paused", "resume", "Paused".to_string())
            } else if bytes > 0 {
                ("active", "pause", "Running".to_string())
            } else {
                ("idle", "pause", "Enabled".to_string())
            };
            if bytes > 0 {
                detail += &format!(" — {} moved", human_bytes(bytes));
            }
            ops.push(nasty_system::Operation {
                kind: "copygc".into(),
                fs: fs.name.clone(),
                target: None,
                run_id: None,
                state: st.into(),
                progress_percent: None,
                last_run_at: None,
                last_duration_secs: None,
                last_outcome: None,
                schedule: None,
                next_run_at: None,
                schedule_error: None,
                detail,
                control: ctrl.into(),
            });
        }
    }
    for (fs, id, progress_percent, detail) in running_copies(state) {
        if !filesystem_visible(&fs, filesystem_filter) {
            continue;
        }
        ops.push(nasty_system::Operation {
            kind: "copy".into(),
            fs,
            target: Some(id),
            run_id: None,
            state: "running".into(),
            progress_percent,
            last_run_at: None,
            last_duration_secs: None,
            last_outcome: None,
            schedule: None,
            next_run_at: None,
            schedule_error: None,
            detail,
            control: "none".into(),
        });
    }
    if !any_evacuating {
        ops.push(evacuate_idle_row());
    }
    ops
}

/// Status phrase for an idle (not-running) scrub row, summarizing the most
/// recent completed run when the engine has it. The pool name is carried by
/// the row's label column, so this is a bare phrase with no "Scrub <fs> —"
/// prefix.
fn scrub_idle_detail(s: &nasty_storage::filesystem::ScrubStatus) -> String {
    use nasty_storage::filesystem::{ScrubErrorKind, ScrubOutcome};
    match (s.last_run_at, s.last_outcome, s.last_error_kind) {
        (None, _, _) => "Never run".into(),
        (Some(_), Some(ScrubOutcome::Ok), _) => "Last run clean".into(),
        (Some(_), Some(ScrubOutcome::Errors), Some(ScrubErrorKind::Corrected)) => {
            "Last run corrected errors".into()
        }
        (Some(_), Some(ScrubOutcome::Errors), Some(ScrubErrorKind::Uncorrected)) => {
            "Last run found uncorrected errors".into()
        }
        (Some(_), Some(ScrubOutcome::Errors), None) => "Last run found errors".into(),
        (Some(_), Some(ScrubOutcome::Failed), Some(ScrubErrorKind::Corrected)) => {
            "Last run failed with corrected errors".into()
        }
        (Some(_), Some(ScrubOutcome::Failed), Some(ScrubErrorKind::Uncorrected)) => {
            "Last run failed with uncorrected errors".into()
        }
        (Some(_), Some(ScrubOutcome::Failed), None) => "Last run failed".into(),
        (Some(_), Some(ScrubOutcome::Cancelled), _) => "Last run cancelled".into(),
        (Some(_), None, _) => "Idle".into(),
    }
}

fn scrub_outcome_name(status: &nasty_storage::filesystem::ScrubStatus) -> Option<&'static str> {
    use nasty_storage::filesystem::{ScrubErrorKind, ScrubOutcome};
    match (status.last_outcome, status.last_error_kind) {
        (Some(ScrubOutcome::Errors), Some(ScrubErrorKind::Corrected)) => Some("corrected"),
        (Some(ScrubOutcome::Errors), Some(ScrubErrorKind::Uncorrected)) => Some("uncorrected"),
        (Some(ScrubOutcome::Ok), _) => Some("ok"),
        (Some(ScrubOutcome::Errors), None) => Some("errors"),
        (Some(ScrubOutcome::Failed), Some(ScrubErrorKind::Corrected)) => Some("failed_corrected"),
        (Some(ScrubOutcome::Failed), Some(ScrubErrorKind::Uncorrected)) => {
            Some("failed_uncorrected")
        }
        (Some(ScrubOutcome::Failed), None) => Some("failed"),
        (Some(ScrubOutcome::Cancelled), _) => Some("cancelled"),
        (None, _) => None,
    }
}

/// An evacuating member whose usage shows nothing left to move. Journal
/// buckets stay allocated until the device is removed, so they don't count.
fn evacuation_drained(has_data: Option<&str>) -> bool {
    has_data
        .unwrap_or_default()
        .split(',')
        .all(|t| matches!(t.trim(), "" | "journal" | "sb"))
}

/// The single informational row shown when no device is evacuating, so the
/// evacuate operation type is acknowledged rather than silently absent.
/// Evacuations are started from the Disks device-removal flow.
fn evacuate_idle_row() -> nasty_system::Operation {
    nasty_system::Operation {
        kind: "evacuate".into(),
        fs: String::new(),
        target: None,
        run_id: None,
        state: "idle".into(),
        progress_percent: None,
        last_run_at: None,
        last_duration_secs: None,
        last_outcome: None,
        schedule: None,
        next_run_at: None,
        schedule_error: None,
        detail: "No evacuation in progress".into(),
        control: "none".into(),
    }
}

/// Compact binary byte formatter for operation detail strings.
fn human_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// Whether sshd's effective config (`sshd -T`) lets a client log in with a
/// password. With UsePAM, keyboard-interactive prompts for the same password.
fn sshd_accepts_passwords(effective: &str) -> Option<bool> {
    let value = |key: &str| {
        effective
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(' '))
            .map(|v| v.trim() == "yes")
    };
    Some(value("passwordauthentication")? || value("kbdinteractiveauthentication")?)
}

#[cfg(test)]
mod sshd_effective_tests {
    use super::sshd_accepts_passwords;

    #[test]
    fn either_password_method_counts_as_password_login() {
        let config = |pw: &str, kbd: &str| {
            format!(
                "port 22\npasswordauthentication {pw}\nkbdinteractiveauthentication {kbd}\nusepam yes\n"
            )
        };
        assert_eq!(sshd_accepts_passwords(&config("no", "no")), Some(false));
        assert_eq!(sshd_accepts_passwords(&config("yes", "no")), Some(true));
        assert_eq!(sshd_accepts_passwords(&config("no", "yes")), Some(true));
    }

    #[test]
    fn missing_keys_are_unknown_not_disabled() {
        assert_eq!(sshd_accepts_passwords(""), None);
        assert_eq!(sshd_accepts_passwords("passwordauthentication no\n"), None);
        // A longer keyword sharing the prefix is not the setting itself.
        assert_eq!(
            sshd_accepts_passwords("passwordauthenticationx no\nkbdinteractiveauthentication no\n"),
            None
        );
    }
}

#[cfg(test)]
mod ssh_key_tests {
    use super::validate_ssh_public_key;

    const ED25519: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICWn6lmf1fzNTbc2IAz8fk8qnex0MMI4hgVfKwkqqq93";
    const ECDSA: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBKZ+ftKTKHlbl4fMGcqdZP6Q8QRekzzP5g94QKiOFz6ajdOYFDnE++tZxClD+rrTBDYHDHjla+DKXBg2g4w86ZY=";
    // Public fixtures only: the FIDO blobs contain an ordinary public key and
    // the "ssh:" application string. No authenticator is needed to parse them.
    const ED25519_SK: &str = "sk-ssh-ed25519@openssh.com AAAAGnNrLXNzaC1lZDI1NTE5QG9wZW5zc2guY29tAAAAICWn6lmf1fzNTbc2IAz8fk8qnex0MMI4hgVfKwkqqq93AAAABHNzaDo=";
    const ECDSA_SK: &str = "sk-ecdsa-sha2-nistp256@openssh.com AAAAInNrLWVjZHNhLXNoYTItbmlzdHAyNTZAb3BlbnNzaC5jb20AAAAIbmlzdHAyNTYAAABBBKZ+ftKTKHlbl4fMGcqdZP6Q8QRekzzP5g94QKiOFz6ajdOYFDnE++tZxClD+rrTBDYHDHjla+DKXBg2g4w86ZYAAAAEc3NoOg==";

    #[tokio::test]
    async fn ssh_key_accepts_regular_and_fido_public_keys() {
        for key in [ED25519, ECDSA, ED25519_SK, ECDSA_SK] {
            validate_ssh_public_key(key).await.unwrap();
            validate_ssh_public_key(&format!("{key} user@host optional comment"))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn ssh_key_rejects_malformed_and_unsupported_keys() {
        for key in [
            "",
            "ssh-ed25519",
            "sk-wawawa dudu",
            "ssh-ed25519 !!!!",
            "ssh-ed25519 AAAA",
            // Correct type header, but no actual Ed25519 public key.
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5",
            // Well-formed SSH type string, but an unknown algorithm.
            "future-key AAAACmZ1dHVyZS1rZXk=",
        ] {
            assert!(validate_ssh_public_key(key).await.is_err(), "{key}");
        }
        let mismatched = ED25519.replacen("ssh-ed25519", "ssh-rsa", 1);
        assert!(validate_ssh_public_key(&mismatched).await.is_err());
    }

    #[tokio::test]
    async fn ssh_key_rejects_multiple_lines_and_non_public_key_formats() {
        for key in [
            format!("{ED25519}\n{ECDSA}"),
            format!("{ED25519}\ninvalid second line"),
            format!("{ED25519}\r{ECDSA}"),
            format!("{ED25519}\0comment"),
            format!("host.example {ED25519}"),
            format!("restrict {ED25519}"),
            format!("# {ED25519}"),
        ] {
            assert!(validate_ssh_public_key(&key).await.is_err(), "{key:?}");
        }
    }

    #[tokio::test]
    async fn ssh_key_accepts_generated_rsa_and_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("key");
        let private = private.to_str().unwrap();
        nasty_common::cmd::run_ok(
            "ssh-keygen",
            &["-q", "-t", "rsa", "-b", "2048", "-N", "", "-f", private],
        )
        .await
        .unwrap();
        let public = format!("{private}.pub");
        let key = tokio::fs::read_to_string(&public).await.unwrap();
        validate_ssh_public_key(key.trim()).await.unwrap();
        nasty_common::cmd::run_ok("ssh-keygen", &["-s", private, "-I", "test", &public])
            .await
            .unwrap();
        let certificate = tokio::fs::read_to_string(format!("{private}-cert.pub"))
            .await
            .unwrap();
        validate_ssh_public_key(certificate.trim()).await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::docker_overlap_warnings;
    use nasty_system::firewall::{CustomRule, PublishedAppPort, Transport};

    fn rule(from: u16, to: u16, transport: Transport) -> CustomRule {
        CustomRule {
            id: "id".into(),
            label: "l".into(),
            transport,
            from,
            to,
            source: None,
            iface: None,
            enabled: true,
        }
    }

    fn pub_port(host: u16, transport: &str, app: &str) -> PublishedAppPort {
        PublishedAppPort {
            app: app.into(),
            host_port: host,
            container_port: host,
            transport: transport.into(),
        }
    }

    #[test]
    fn warns_on_tcp_overlap() {
        let w = docker_overlap_warnings(
            &rule(8080, 8080, Transport::Tcp),
            &[pub_port(8080, "tcp", "nginx")],
        );
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("nginx"), "got: {:?}", w);
    }

    #[test]
    fn no_warn_on_transport_or_port_mismatch() {
        assert!(
            docker_overlap_warnings(
                &rule(8080, 8080, Transport::Tcp),
                &[pub_port(8080, "udp", "x")]
            )
            .is_empty()
        );
        assert!(
            docker_overlap_warnings(
                &rule(8080, 8080, Transport::Tcp),
                &[pub_port(9090, "tcp", "x")]
            )
            .is_empty()
        );
    }

    #[test]
    fn warns_for_each_app_in_range() {
        let w = docker_overlap_warnings(
            &rule(8000, 8100, Transport::Tcp),
            &[pub_port(8080, "tcp", "a"), pub_port(8090, "tcp", "b")],
        );
        assert_eq!(w.len(), 2);
    }
}

#[cfg(test)]
mod operations_tests {
    use super::{
        diagnostics_access, evacuate_idle_row, evacuation_drained, filesystem_visible,
        scrub_idle_detail, scrub_outcome_name, system_inventory_access_error,
    };
    use crate::auth::{Role, Session};
    use nasty_storage::filesystem::{ScrubErrorKind, ScrubOutcome, ScrubStatus};

    fn session(filesystem: bool, owner: bool) -> Session {
        Session {
            token: "token".into(),
            username: "user".into(),
            role: Role::ReadOnly,
            file_principal: None,
            filesystem: filesystem.then(|| "tank".into()),
            owner: owner.then(|| "token-a".into()),
            created_at: 0,
            must_change_password: false,
            client_ip: None,
        }
    }

    #[test]
    fn aggregate_system_reads_fail_closed_when_the_scope_cannot_be_applied() {
        assert!(system_inventory_access_error("system.status", &session(false, false)).is_none());
        assert!(system_inventory_access_error("system.status", &session(true, false)).is_some());
        assert!(system_inventory_access_error("system.status", &session(false, true)).is_some());
        assert!(
            system_inventory_access_error("system.operations.list", &session(true, false))
                .is_none()
        );
        assert!(
            system_inventory_access_error("system.operations.list", &session(false, true))
                .is_some()
        );
        assert!(filesystem_visible("tank", Some("tank")));
        assert!(!filesystem_visible("other", Some("tank")));
        assert!(filesystem_visible("other", None));
    }

    #[test]
    fn diagnostics_only_allow_unscoped_admins() {
        let mut admin = session(false, false);
        admin.role = Role::Admin;
        assert!(diagnostics_access(&admin));
        for role in [Role::Operator, Role::ReadOnly, Role::User] {
            admin.role = role;
            assert!(!diagnostics_access(&admin));
        }
        for mut scoped in [session(true, false), session(false, true)] {
            scoped.role = Role::Admin;
            assert!(!diagnostics_access(&scoped));
        }
    }

    fn status(last_run_at: Option<i64>, last_outcome: Option<ScrubOutcome>) -> ScrubStatus {
        ScrubStatus {
            running: false,
            started_at: None,
            progress_percent: None,
            last_run_at,
            last_duration_secs: None,
            last_outcome,
            last_output: None,
            run_id: None,
            last_exit_code: None,
            last_corrected_bytes: None,
            last_uncorrected_bytes: None,
            last_error_kind: None,
            bcachefs_tools_version: None,
            kernel_version: None,
            bcachefs_module_version: None,
            cancel_requested: false,
            raw: String::new(),
        }
    }

    #[test]
    fn scrub_idle_detail_never_run() {
        // The pool name is shown by the row's label column now, so the detail
        // is a bare status phrase with no "Scrub <fs> —" prefix.
        assert_eq!(scrub_idle_detail(&status(None, None)), "Never run");
    }

    #[test]
    fn scrub_idle_detail_summarizes_last_outcome() {
        assert_eq!(
            scrub_idle_detail(&status(Some(1_700_000_000), Some(ScrubOutcome::Ok))),
            "Last run clean"
        );
        assert_eq!(
            scrub_idle_detail(&status(Some(1_700_000_000), Some(ScrubOutcome::Errors))),
            "Last run found errors"
        );
        let mut corrected = status(Some(1_700_000_000), Some(ScrubOutcome::Errors));
        corrected.last_error_kind = Some(ScrubErrorKind::Corrected);
        assert_eq!(scrub_idle_detail(&corrected), "Last run corrected errors");
        assert_eq!(scrub_outcome_name(&corrected), Some("corrected"));
        let mut uncorrected = status(Some(1_700_000_000), Some(ScrubOutcome::Errors));
        uncorrected.last_error_kind = Some(ScrubErrorKind::Uncorrected);
        assert_eq!(
            scrub_idle_detail(&uncorrected),
            "Last run found uncorrected errors"
        );
        assert_eq!(scrub_outcome_name(&uncorrected), Some("uncorrected"));
        uncorrected.last_outcome = Some(ScrubOutcome::Failed);
        assert_eq!(
            scrub_idle_detail(&uncorrected),
            "Last run failed with uncorrected errors"
        );
        assert_eq!(scrub_outcome_name(&uncorrected), Some("failed_uncorrected"));
        assert_eq!(
            scrub_idle_detail(&status(Some(1_700_000_000), Some(ScrubOutcome::Failed))),
            "Last run failed"
        );
        assert_eq!(
            scrub_idle_detail(&status(Some(1_700_000_000), Some(ScrubOutcome::Cancelled))),
            "Last run cancelled"
        );
    }

    #[test]
    fn scrub_idle_detail_ran_but_no_outcome() {
        // last_run_at present but outcome missing (older state) → plain idle.
        assert_eq!(
            scrub_idle_detail(&status(Some(1_700_000_000), None)),
            "Idle"
        );
    }

    #[test]
    fn evacuation_drained_ignores_journal_only() {
        assert!(evacuation_drained(None));
        assert!(evacuation_drained(Some("journal")));
        assert!(!evacuation_drained(Some("journal,btree")));
        assert!(!evacuation_drained(Some("parity,stripe")));
    }

    #[test]
    fn evacuate_idle_row_shape() {
        let r = evacuate_idle_row();
        assert_eq!(r.kind, "evacuate");
        assert_eq!(r.state, "idle");
        assert_eq!(r.control, "none");
        assert!(r.target.is_none());
        assert!(r.schedule.is_none());
        assert!(r.next_run_at.is_none());
        assert!(r.schedule_error.is_none());
        assert_eq!(r.detail, "No evacuation in progress");
    }
}

#[cfg(test)]
mod locate_tests {
    use super::{is_current_locate, next_locate_generation};

    #[test]
    fn a_later_locate_request_supersedes_the_earlier_timer() {
        let bay = ("0:0:8:0".to_string(), "Slot-locate-test".to_string());
        let first = next_locate_generation(&bay);
        assert!(is_current_locate(&bay, first));
        let second = next_locate_generation(&bay);
        assert!(!is_current_locate(&bay, first));
        assert!(is_current_locate(&bay, second));
        let other = ("0:0:8:0".to_string(), "Slot-other-test".to_string());
        assert!(!is_current_locate(&other, second));
    }
}
