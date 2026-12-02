use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{Mutex, OwnedMutexGuard, RwLock};

const STATE_PATH: &str = "/var/lib/nasty/alerts.json";
const STATE_DIR: &str = "/var/lib/nasty";

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AlertRule {
    /// Unique rule identifier.
    pub id: String,
    /// Human-readable rule name.
    pub name: String,
    /// Whether the rule is active and evaluated.
    pub enabled: bool,
    /// The system metric this rule monitors.
    pub metric: AlertMetric,
    /// Comparison operator applied between the metric value and the threshold.
    pub condition: AlertCondition,
    /// Threshold value the metric is compared against.
    pub threshold: f64,
    /// Severity level when the rule fires.
    pub severity: AlertSeverity,
    /// Disk temperature rules only: limit the rule to one kind of disk.
    /// `None` applies it to every disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_type: Option<DiskType>,
}

/// Kind of disk, for temperature limits: NVMe and SATA SSDs run hotter
/// than spinning disks without harm (#1081).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DiskType {
    Hdd,
    Ssd,
    Nvme,
}

impl DiskType {
    /// A disk of unknown kind gets HDD limits, the strictest.
    pub fn from_smart(nvme: bool, rotational: Option<bool>) -> Self {
        match (nvme, rotational) {
            (true, _) => Self::Nvme,
            (false, Some(false)) => Self::Ssd,
            _ => Self::Hdd,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AlertMetric {
    FsUsagePercent,
    CpuLoadPercent,
    MemoryUsagePercent,
    DiskTemperature,
    SmartHealth,
    /// One critical ATA SMART attribute has reported a non-zero raw
    /// value. Distinct from `SmartHealth` (drive's overall self-
    /// assessment) so operators can tune the two independently — a
    /// drive can accumulate reallocated sectors long before its
    /// overall self-assessment trips, and the attribute-level alert
    /// is where the early-warning signal lives. The "critical" set
    /// is sourced from Scrutiny's metadata table (Backblaze drive-
    /// stats failure-rate analysis); see CRITICAL_ATA_ATTRIBUTES.
    SmartAttribute,
    SwapUsagePercent,
    // bcachefs health (always-on, threshold ignored)
    BcachefsDegraded,
    BcachefsDeviceError,
    BcachefsDeviceState,
    BcachefsIOErrors,
    BcachefsScrubErrors,
    BcachefsReconcileStalled,
    /// Root partition free space in GB.
    RootDiskFreeGb,
    /// /boot (ESP) free space in MB. Tiny by design (often 250–512 MB)
    /// and a single kernel+initrd pair is ~50 MB, so an MB-scale alert
    /// gives users meaningful warning before the next system update's
    /// switch-to-configuration step fails with ENOSPC trying to copy
    /// the new initrd onto the ESP.
    BootDiskFreeMb,
    /// Days remaining before a managed ACME certificate expires.
    CertificateExpiryDays,
    /// Caddy reported a failed ACME issuance or renewal attempt.
    CertificateRenewalFailure,
    /// The latest recorded run for a backup profile failed.
    BackupFailure,
    // Kernel error monitoring
    KernelErrors,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AlertCondition {
    Above,
    Below,
    Equals,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AlertSeverity {
    Warning,
    Critical,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct ActiveAlert {
    /// ID of the rule that triggered this alert.
    pub rule_id: String,
    /// Name of the rule that triggered this alert.
    pub rule_name: String,
    /// Severity level of the alert.
    pub severity: AlertSeverity,
    /// Metric that triggered the alert.
    pub metric: AlertMetric,
    /// Human-readable description of the alert condition.
    pub message: String,
    /// Current metric value at the time the alert was evaluated.
    pub current_value: f64,
    /// Threshold value configured in the rule.
    pub threshold: f64,
    /// Identifier of the specific resource that triggered the alert (e.g. filesystem name, device path).
    pub source: String,
}

/// One continuous occurrence of an alert condition. A condition that resolves
/// and later fires again receives a new instance ID and must be acknowledged
/// separately.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AlertOccurrence {
    #[serde(flatten)]
    pub alert: ActiveAlert,
    pub instance_id: String,
    pub acknowledged: bool,
    pub acknowledged_at: Option<String>,
    pub acknowledged_by: Option<String>,
}

impl Deref for AlertOccurrence {
    type Target = ActiveAlert;

    fn deref(&self) -> &Self::Target {
        &self.alert
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AlertAcknowledgement {
    pub instance_id: String,
    pub acknowledged_at: String,
    pub acknowledged_by: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct AlertInstanceState {
    instance_id: String,
    alert: ActiveAlert,
    acknowledged_at: Option<String>,
    acknowledged_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct AlertState {
    rules: Vec<AlertRule>,
    #[serde(default)]
    active_instances: Vec<AlertInstanceState>,
    #[serde(skip)]
    dirty: bool,
}

pub struct AlertService {
    state: Arc<RwLock<AlertState>>,
    evaluation_lock: Arc<Mutex<()>>,
    revision: Arc<AtomicU64>,
}

impl AlertService {
    pub async fn new() -> Self {
        let mut state = load_state().await;

        // Seed default rules on first run, and backfill any new defaults
        // added in later versions (matched by id).
        let defaults = default_rules();
        if state.rules.is_empty() {
            state.rules = defaults;
            save_state(&state).await.ok();
        } else {
            let mut added = scope_legacy_temperature_rules(&mut state.rules);
            for default in &defaults {
                if !state.rules.iter().any(|r| r.id == default.id) {
                    state.rules.push(default.clone());
                    added = true;
                }
            }
            if added {
                save_state(&state).await.ok();
            }
        }

        Self {
            state: Arc::new(RwLock::new(state)),
            evaluation_lock: Arc::new(Mutex::new(())),
            revision: Arc::new(AtomicU64::new(0)),
        }
    }

    pub async fn list_rules(&self) -> Vec<AlertRule> {
        self.state.read().await.rules.clone()
    }

    pub async fn create_rule(&self, rule: AlertRule) -> Result<AlertRule, String> {
        let mut state = self.state.write().await;
        if state.rules.iter().any(|r| r.id == rule.id) {
            return Err("rule ID already exists".into());
        }
        if rule.disk_type.is_some() && rule.metric != AlertMetric::DiskTemperature {
            return Err("disk_type applies only to disk temperature rules".into());
        }
        let rule = AlertRule {
            id: if rule.id.is_empty() {
                uuid_v4()
            } else {
                rule.id
            },
            ..rule
        };
        state.rules.push(rule.clone());
        save_state(&state).await.map_err(|e| e.to_string())?;
        state.dirty = false;
        self.revision.fetch_add(1, Ordering::AcqRel);
        Ok(rule)
    }

    pub async fn update_rule(
        &self,
        id: &str,
        update: AlertRuleUpdate,
    ) -> Result<AlertRule, String> {
        let mut state = self.state.write().await;
        let rule = state
            .rules
            .iter_mut()
            .find(|r| r.id == id)
            .ok_or_else(|| "rule not found".to_string())?;

        if let Some(name) = update.name {
            rule.name = name;
        }
        if let Some(enabled) = update.enabled {
            rule.enabled = enabled;
        }
        if let Some(threshold) = update.threshold {
            rule.threshold = threshold;
        }
        if let Some(severity) = update.severity {
            rule.severity = severity;
        }

        let rule = rule.clone();
        save_state(&state).await.map_err(|e| e.to_string())?;
        state.dirty = false;
        self.revision.fetch_add(1, Ordering::AcqRel);
        Ok(rule)
    }

    pub async fn delete_rule(&self, id: &str) -> Result<(), String> {
        let mut state = self.state.write().await;
        let before = state.rules.len();
        state.rules.retain(|r| r.id != id);
        if state.rules.len() == before {
            return Err("rule not found".into());
        }
        save_state(&state).await.map_err(|e| e.to_string())?;
        state.dirty = false;
        self.revision.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Evaluate all enabled rules against current system state.
    /// Reads the configured root partition free space via `statvfs("/")`
    /// and the ESP free space via `statvfs("/boot")`.
    pub async fn evaluate(
        &self,
        stats: &super::SystemStats,
        filesystems: &[FsUsage],
        disk_health: &[DiskHealthSummary],
        bcachefs_health: &[BcachefsHealth],
        kernel_errors: &KernelErrorAlert,
        certificates: &[CertificateHealth],
    ) -> (Vec<ActiveAlert>, Vec<AlertMetric>) {
        let state = self.state.read().await;
        let disk_free = DiskFreeSpace {
            root_free_gb: root_free_gb(),
            boot_free_mb: boot_free_mb(),
        };
        let mut unavailable = Vec::new();
        if disk_free.root_free_gb.is_none() {
            unavailable.push(AlertMetric::RootDiskFreeGb);
        }
        if disk_free.boot_free_mb.is_none() {
            unavailable.push(AlertMetric::BootDiskFreeMb);
        }
        let mut alerts = evaluate_rules(
            &state.rules,
            stats,
            filesystems,
            disk_health,
            bcachefs_health,
            kernel_errors,
            disk_free,
        );
        alerts.extend(evaluate_certificate_rules(&state.rules, certificates));
        (alerts, unavailable)
    }

    pub async fn evaluate_backup_failures(
        &self,
        backup_failures: &[BackupFailure],
    ) -> Vec<ActiveAlert> {
        let state = self.state.read().await;
        evaluate_backup_rules(&state.rules, backup_failures)
    }

    /// Serialize evaluation and acknowledgement so neither can overwrite the
    /// other's occurrence state.
    pub async fn lock_evaluation(&self) -> OwnedMutexGuard<()> {
        self.evaluation_lock.clone().lock_owned().await
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub async fn is_active_unacknowledged(&self, instance_id: &str) -> bool {
        self.state
            .read()
            .await
            .active_instances
            .iter()
            .any(|instance| {
                instance.instance_id == instance_id && instance.acknowledged_at.is_none()
            })
    }

    pub async fn reconcile_active(
        &self,
        alerts: Vec<ActiveAlert>,
        is_observed: impl Fn(&ActiveAlert) -> bool,
    ) -> Vec<AlertOccurrence> {
        let mut state = self.state.write().await;
        let enabled_rule_ids: std::collections::HashSet<_> = state
            .rules
            .iter()
            .filter(|rule| rule.enabled)
            .map(|rule| rule.id.as_str())
            .collect();
        let is_enabled =
            |rule_id: &str| rule_id == "mount-failure" || enabled_rule_ids.contains(rule_id);
        let existing: Vec<_> = state
            .active_instances
            .iter()
            .filter(|instance| is_enabled(&instance.alert.rule_id))
            .cloned()
            .collect();
        let alerts = alerts
            .into_iter()
            .filter(|alert| is_enabled(&alert.rule_id))
            .collect();
        let (instances, occurrences) = reconcile_instances(&existing, alerts, is_observed);
        let lifecycle_changed = !same_instance_lifecycle(&instances, &state.active_instances);
        state.active_instances = instances;
        self.revision.fetch_add(1, Ordering::AcqRel);
        if lifecycle_changed {
            state.dirty = true;
        }
        if state.dirty {
            if let Err(e) = save_state(&state).await {
                tracing::warn!("failed to persist alert occurrence state: {e}");
            } else {
                state.dirty = false;
            }
        }
        occurrences
    }

    pub async fn acknowledge(
        &self,
        instance_id: &str,
        username: &str,
    ) -> Result<AlertAcknowledgement, String> {
        let mut state = self.state.write().await;
        let mut candidate = state.clone();
        let acknowledgement = mark_acknowledged(
            &mut candidate.active_instances,
            instance_id,
            username,
            &chrono::Utc::now().to_rfc3339(),
        )?;
        save_state(&candidate).await.map_err(|e| e.to_string())?;
        candidate.dirty = false;
        *state = candidate;
        self.revision.fetch_add(1, Ordering::AcqRel);
        Ok(acknowledgement)
    }
}

fn reconcile_instances(
    existing: &[AlertInstanceState],
    alerts: Vec<ActiveAlert>,
    is_observed: impl Fn(&ActiveAlert) -> bool,
) -> (Vec<AlertInstanceState>, Vec<AlertOccurrence>) {
    let mut instances = Vec::with_capacity(alerts.len());
    let mut occurrences = Vec::with_capacity(alerts.len());
    let mut remaining = existing.to_vec();

    for alert in alerts {
        let mut instance = remaining
            .iter()
            .position(|instance| {
                instance.alert.rule_id == alert.rule_id
                    && instance.alert.source == alert.source
                    && (alert.metric != AlertMetric::BackupFailure
                        || instance.alert.message == alert.message)
                    && !smart_counter_grew_since_ack(instance, &alert)
            })
            .map(|position| remaining.remove(position))
            .unwrap_or_else(|| AlertInstanceState {
                instance_id: uuid_v4(),
                alert: alert.clone(),
                acknowledged_at: None,
                acknowledged_by: None,
            });
        instance.alert = alert.clone();
        occurrences.push(occurrence_with_alert(&instance, alert));
        instances.push(instance);
    }

    // Absence only proves resolution when this occurrence's own signal was
    // observed. Keep unrelated or per-resource telemetry gaps last-known-good.
    for instance in remaining {
        if !is_observed(&instance.alert) {
            occurrences.push(occurrence_from(&instance));
            instances.push(instance);
        }
    }

    (instances, occurrences)
}

/// SMART error counters never fall back to zero, so an acknowledged
/// attribute alert would otherwise stay silent for the drive's life. Growth
/// is new damage: start a fresh, unacknowledged occurrence (#1094).
fn smart_counter_grew_since_ack(instance: &AlertInstanceState, alert: &ActiveAlert) -> bool {
    alert.metric == AlertMetric::SmartAttribute
        && instance.acknowledged_at.is_some()
        && alert.current_value > instance.alert.current_value
}

fn same_instance_lifecycle(left: &[AlertInstanceState], right: &[AlertInstanceState]) -> bool {
    left.len() == right.len()
        && left.iter().all(|left| {
            right.iter().any(|right| {
                left.instance_id == right.instance_id
                    && left.alert.rule_id == right.alert.rule_id
                    && left.alert.source == right.alert.source
                    && left.acknowledged_at == right.acknowledged_at
                    && left.acknowledged_by == right.acknowledged_by
            })
        })
}

fn occurrence_from(instance: &AlertInstanceState) -> AlertOccurrence {
    occurrence_with_alert(instance, instance.alert.clone())
}

fn occurrence_with_alert(instance: &AlertInstanceState, alert: ActiveAlert) -> AlertOccurrence {
    AlertOccurrence {
        alert,
        instance_id: instance.instance_id.clone(),
        acknowledged: instance.acknowledged_at.is_some(),
        acknowledged_at: instance.acknowledged_at.clone(),
        acknowledged_by: instance.acknowledged_by.clone(),
    }
}

fn mark_acknowledged(
    instances: &mut [AlertInstanceState],
    instance_id: &str,
    username: &str,
    acknowledged_at: &str,
) -> Result<AlertAcknowledgement, String> {
    let instance = instances
        .iter_mut()
        .find(|instance| instance.instance_id == instance_id)
        .ok_or_else(|| "alert is no longer active".to_string())?;

    let at = instance
        .acknowledged_at
        .get_or_insert_with(|| acknowledged_at.to_string())
        .clone();
    let by = instance
        .acknowledged_by
        .get_or_insert_with(|| username.to_string())
        .clone();
    Ok(AlertAcknowledgement {
        instance_id: instance.instance_id.clone(),
        acknowledged_at: at,
        acknowledged_by: by,
    })
}

/// Free-space readings for the alert metrics that need them. Bundled
/// so the rule evaluator's signature stays manageable and so tests
/// can express "/boot unknown, / known" without juggling positional
/// `Option<f64>` args.
#[derive(Debug, Clone, Copy, Default)]
struct DiskFreeSpace {
    root_free_gb: Option<f64>,
    boot_free_mb: Option<f64>,
}

/// Pure rule dispatch — no I/O, no async, no shared state. Disk-free
/// values are injected via `DiskFreeSpace` so tests don't depend on
/// `statvfs("/")` / `statvfs("/boot")` and can drive every metric.
fn evaluate_rules(
    rules: &[AlertRule],
    stats: &super::SystemStats,
    filesystems: &[FsUsage],
    disk_health: &[DiskHealthSummary],
    bcachefs_health: &[BcachefsHealth],
    kernel_errors: &KernelErrorAlert,
    disk_free: DiskFreeSpace,
) -> Vec<ActiveAlert> {
    let mut alerts = Vec::new();

    for rule in rules.iter().filter(|r| r.enabled) {
        match rule.metric {
            AlertMetric::FsUsagePercent => {
                for fs in filesystems {
                    if fs.total_bytes == 0 {
                        continue;
                    }
                    let pct = (fs.used_bytes as f64 / fs.total_bytes as f64) * 100.0;
                    if check_condition(pct, &rule.condition, rule.threshold) {
                        alerts.push(ActiveAlert {
                            rule_id: rule.id.clone(),
                            rule_name: rule.name.clone(),
                            severity: rule.severity.clone(),
                            metric: rule.metric.clone(),
                            message: format!(
                                "Filesystem \"{}\" usage at {:.1}% (threshold: {:.0}%)",
                                fs.name, pct, rule.threshold
                            ),
                            current_value: pct,
                            threshold: rule.threshold,
                            source: fs.name.clone(),
                        });
                    }
                }
            }
            AlertMetric::CpuLoadPercent => {
                let pct = if stats.cpu.count > 0 {
                    (stats.cpu.load_1 / stats.cpu.count as f64) * 100.0
                } else {
                    0.0
                };
                if check_condition(pct, &rule.condition, rule.threshold) {
                    alerts.push(ActiveAlert {
                        rule_id: rule.id.clone(),
                        rule_name: rule.name.clone(),
                        severity: rule.severity.clone(),
                        metric: rule.metric.clone(),
                        message: format!(
                            "CPU load at {:.1}% (threshold: {:.0}%)",
                            pct, rule.threshold
                        ),
                        current_value: pct,
                        threshold: rule.threshold,
                        source: "cpu".into(),
                    });
                }
            }
            AlertMetric::MemoryUsagePercent => {
                if stats.memory.total_bytes > 0 {
                    let pct =
                        (stats.memory.used_bytes as f64 / stats.memory.total_bytes as f64) * 100.0;
                    if check_condition(pct, &rule.condition, rule.threshold) {
                        alerts.push(ActiveAlert {
                            rule_id: rule.id.clone(),
                            rule_name: rule.name.clone(),
                            severity: rule.severity.clone(),
                            metric: rule.metric.clone(),
                            message: format!(
                                "Memory usage at {:.1}% (threshold: {:.0}%)",
                                pct, rule.threshold
                            ),
                            current_value: pct,
                            threshold: rule.threshold,
                            source: "memory".into(),
                        });
                    }
                }
            }
            AlertMetric::SwapUsagePercent => {
                if stats.memory.swap_total_bytes > 0 {
                    let pct = (stats.memory.swap_used_bytes as f64
                        / stats.memory.swap_total_bytes as f64)
                        * 100.0;
                    if check_condition(pct, &rule.condition, rule.threshold) {
                        alerts.push(ActiveAlert {
                            rule_id: rule.id.clone(),
                            rule_name: rule.name.clone(),
                            severity: rule.severity.clone(),
                            metric: rule.metric.clone(),
                            message: format!(
                                "Swap usage at {:.1}% (threshold: {:.0}%)",
                                pct, rule.threshold
                            ),
                            current_value: pct,
                            threshold: rule.threshold,
                            source: "swap".into(),
                        });
                    }
                }
            }
            AlertMetric::DiskTemperature => {
                for disk in disk_health {
                    if rule.disk_type.is_some_and(|t| t != disk.disk_type) {
                        continue;
                    }
                    if let Some(temp) = disk.temperature_c {
                        let val = temp as f64;
                        if check_condition(val, &rule.condition, rule.threshold) {
                            alerts.push(ActiveAlert {
                                rule_id: rule.id.clone(),
                                rule_name: rule.name.clone(),
                                severity: rule.severity.clone(),
                                metric: rule.metric.clone(),
                                message: format!(
                                    "Disk {} temperature at {}°C (threshold: {:.0}°C)",
                                    disk.label(),
                                    temp,
                                    rule.threshold
                                ),
                                current_value: val,
                                threshold: rule.threshold,
                                source: disk.label(),
                            });
                        }
                    }
                }
            }
            AlertMetric::SmartHealth => {
                // threshold=1 means "alert when health_passed == false".
                // Skip disks where SMART itself is UNAVAILABLE (USB-SATA
                // bridge without `-d sat`, controller that doesn't proxy
                // SMART, unsupported transport, …) — "no data" isn't
                // "FAILED", and firing a critical alert on every disk
                // the metrics service can't read SMART for would be a
                // false-positive storm. The disk still appears in the
                // WebUI Disks page with status UNAVAILABLE, so the
                // operator sees the gap.
                for disk in disk_health {
                    if disk.smart_status == "UNAVAILABLE" {
                        continue;
                    }
                    if !disk.health_passed {
                        alerts.push(ActiveAlert {
                            rule_id: rule.id.clone(),
                            rule_name: rule.name.clone(),
                            severity: rule.severity.clone(),
                            metric: rule.metric.clone(),
                            message: format!("Disk {} SMART health check FAILED", disk.label()),
                            current_value: 0.0,
                            threshold: rule.threshold,
                            source: disk.label(),
                        });
                    }
                }
            }
            AlertMetric::SmartAttribute => {
                // Threshold is the raw_value above which the alert
                // fires. Default rule uses 0 — i.e. "any non-zero value
                // on a critical attribute". Operators with drives that
                // already carry a handful of reallocated sectors and
                // aren't yet ready to replace can raise the threshold
                // to "wake me up only when it grows past N".
                //
                // We deliberately don't skip UNAVAILABLE here either:
                // those drives have empty `critical_attrs_with_value`
                // by construction (no SMART data = no attributes), so
                // the inner loop naturally skips them without a
                // special case.
                for disk in disk_health {
                    for &(attr_id, raw) in &disk.critical_attrs_with_value {
                        if raw as f64 <= rule.threshold {
                            continue;
                        }
                        let name = CRITICAL_ATA_ATTRIBUTES
                            .iter()
                            .find(|(id, _)| *id == attr_id)
                            .map(|(_, n)| *n)
                            .unwrap_or("Unknown");
                        alerts.push(ActiveAlert {
                            rule_id: rule.id.clone(),
                            rule_name: rule.name.clone(),
                            severity: rule.severity.clone(),
                            metric: rule.metric.clone(),
                            message: format!(
                                "Disk {} attribute {} (id {}) raw value is {} — drive needs attention before SMART overall status flips",
                                disk.label(),
                                name,
                                attr_id,
                                raw
                            ),
                            current_value: raw as f64,
                            threshold: rule.threshold,
                            // Per-attribute source so distinct attrs on
                            // the same drive produce distinct alerts.
                            source: format!("{}#{}", disk.label(), attr_id),
                        });
                    }
                }
            }
            // ── bcachefs health checks (always-on, threshold ignored) ──
            AlertMetric::BcachefsDegraded => {
                for fs in bcachefs_health {
                    if fs.degraded {
                        alerts.push(ActiveAlert {
                            rule_id: rule.id.clone(),
                            rule_name: rule.name.clone(),
                            severity: rule.severity.clone(),
                            metric: rule.metric.clone(),
                            message: format!(
                                "Filesystem \"{}\" is running in DEGRADED mode (missing device)",
                                fs.fs_name
                            ),
                            current_value: 1.0,
                            threshold: 0.0,
                            source: fs.fs_name.clone(),
                        });
                    }
                }
            }
            AlertMetric::BcachefsDeviceState => {
                for fs in bcachefs_health {
                    for dev in &fs.devices {
                        if dev.state != "rw" && dev.state != "spare" {
                            alerts.push(ActiveAlert {
                                    rule_id: rule.id.clone(),
                                    rule_name: rule.name.clone(),
                                    severity: rule.severity.clone(),
                                    metric: rule.metric.clone(),
                                    message: format!(
                                        "Device {} in filesystem \"{}\" is in '{}' state (expected 'rw')",
                                        dev.path, fs.fs_name, dev.state
                                    ),
                                    current_value: 0.0,
                                    threshold: 0.0,
                                    source: dev.path.clone(),
                                });
                        }
                    }
                }
            }
            AlertMetric::BcachefsDeviceError => {
                for fs in bcachefs_health {
                    for dev in &fs.devices {
                        if dev.has_errors {
                            alerts.push(ActiveAlert {
                                rule_id: rule.id.clone(),
                                rule_name: rule.name.clone(),
                                severity: rule.severity.clone(),
                                metric: rule.metric.clone(),
                                message: format!(
                                    "Device {} in filesystem \"{}\" has IO errors",
                                    dev.path, fs.fs_name
                                ),
                                current_value: 1.0,
                                threshold: 0.0,
                                source: dev.path.clone(),
                            });
                        }
                    }
                }
            }
            AlertMetric::BcachefsIOErrors => {
                for fs in bcachefs_health {
                    if fs.io_error_count > 0 {
                        alerts.push(ActiveAlert {
                            rule_id: rule.id.clone(),
                            rule_name: rule.name.clone(),
                            severity: rule.severity.clone(),
                            metric: rule.metric.clone(),
                            message: format!(
                                "Filesystem \"{}\" has {} IO errors",
                                fs.fs_name, fs.io_error_count
                            ),
                            current_value: fs.io_error_count as f64,
                            threshold: 0.0,
                            source: fs.fs_name.clone(),
                        });
                    }
                }
            }
            AlertMetric::BcachefsScrubErrors => {
                for fs in bcachefs_health {
                    if fs.scrub_errors {
                        alerts.push(ActiveAlert {
                            rule_id: rule.id.clone(),
                            rule_name: rule.name.clone(),
                            severity: rule.severity.clone(),
                            metric: rule.metric.clone(),
                            message: format!(
                                "Filesystem \"{}\" scrub found data corruption",
                                fs.fs_name
                            ),
                            current_value: 1.0,
                            threshold: 0.0,
                            source: fs.fs_name.clone(),
                        });
                    }
                }
            }
            AlertMetric::BcachefsReconcileStalled => {
                for fs in bcachefs_health {
                    if fs.reconcile_stalled {
                        alerts.push(ActiveAlert {
                                rule_id: rule.id.clone(),
                                rule_name: rule.name.clone(),
                                severity: rule.severity.clone(),
                                metric: rule.metric.clone(),
                                message: format!(
                                    "Filesystem \"{}\" reconcile looks stalled — pending background work hasn't progressed in over 30 minutes",
                                    fs.fs_name
                                ),
                                current_value: 1.0,
                                threshold: 0.0,
                                source: fs.fs_name.clone(),
                            });
                    }
                }
            }
            AlertMetric::KernelErrors => {
                let val = kernel_errors.total_count as f64;
                if check_condition(val, &rule.condition, rule.threshold) {
                    let cat_list = if kernel_errors.categories.is_empty() {
                        "none".to_string()
                    } else {
                        kernel_errors.categories.join(", ")
                    };
                    alerts.push(ActiveAlert {
                        rule_id: rule.id.clone(),
                        rule_name: rule.name.clone(),
                        severity: rule.severity.clone(),
                        metric: rule.metric.clone(),
                        message: format!(
                            "{} kernel error(s) detected (categories: {})",
                            kernel_errors.total_count, cat_list
                        ),
                        current_value: val,
                        threshold: rule.threshold,
                        source: "kernel".into(),
                    });
                }
            }
            AlertMetric::RootDiskFreeGb => {
                if let Some(free_gb) = disk_free.root_free_gb
                    && check_condition(free_gb, &rule.condition, rule.threshold)
                {
                    alerts.push(ActiveAlert {
                        rule_id: rule.id.clone(),
                        rule_name: rule.name.clone(),
                        severity: rule.severity.clone(),
                        metric: rule.metric.clone(),
                        message: format!(
                            "Root partition has {:.1} GB free (threshold: {:.0} GB)",
                            free_gb, rule.threshold
                        ),
                        current_value: free_gb,
                        threshold: rule.threshold,
                        source: "/".into(),
                    });
                }
            }
            AlertMetric::BootDiskFreeMb => {
                if let Some(free_mb) = disk_free.boot_free_mb
                    && check_condition(free_mb, &rule.condition, rule.threshold)
                {
                    alerts.push(ActiveAlert {
                        rule_id: rule.id.clone(),
                        rule_name: rule.name.clone(),
                        severity: rule.severity.clone(),
                        metric: rule.metric.clone(),
                        // Mention the actionable remedy in the message
                        // so the user doesn't have to dig — the typical
                        // path is "trim old generations" not "resize ESP".
                        // `nasty-cleanup all` is the one-shot helper that
                        // does delete-old-generations + nix-gc +
                        // switch-to-configuration boot in order.
                        message: format!(
                            "/boot has {:.0} MB free (threshold: {:.0} MB). The next system update may fail to install its initrd. Run `nasty-cleanup all` to reclaim space.",
                            free_mb, rule.threshold
                        ),
                        current_value: free_mb,
                        threshold: rule.threshold,
                        source: "/boot".into(),
                    });
                }
            }
            AlertMetric::CertificateExpiryDays
            | AlertMetric::CertificateRenewalFailure
            | AlertMetric::BackupFailure => {
                // Evaluated separately because these states are not part of
                // the metrics-service snapshot.
            }
        }
    }

    alerts
}

fn evaluate_certificate_rules(
    rules: &[AlertRule],
    certificates: &[CertificateHealth],
) -> Vec<ActiveAlert> {
    let mut alerts = Vec::new();
    for rule in rules.iter().filter(|rule| rule.enabled) {
        match rule.metric {
            AlertMetric::CertificateExpiryDays => {
                for certificate in certificates {
                    let Some(days) = certificate.expires_in_days else {
                        continue;
                    };
                    let value = days as f64;
                    if !check_condition(value, &rule.condition, rule.threshold) {
                        continue;
                    }
                    let message = if days < 0 {
                        format!(
                            "TLS certificate for {} expired {} day(s) ago",
                            certificate.host,
                            days.unsigned_abs()
                        )
                    } else {
                        format!(
                            "TLS certificate for {} expires in {days} day(s) (threshold: {:.0} days)",
                            certificate.host, rule.threshold
                        )
                    };
                    alerts.push(ActiveAlert {
                        rule_id: rule.id.clone(),
                        rule_name: rule.name.clone(),
                        severity: rule.severity.clone(),
                        metric: rule.metric.clone(),
                        message,
                        current_value: value,
                        threshold: rule.threshold,
                        source: certificate.host.clone(),
                    });
                }
            }
            AlertMetric::CertificateRenewalFailure => {
                if !check_condition(1.0, &rule.condition, rule.threshold) {
                    continue;
                }
                for certificate in certificates {
                    let Some(error) = certificate.renewal_error.as_deref() else {
                        continue;
                    };
                    alerts.push(ActiveAlert {
                        rule_id: rule.id.clone(),
                        rule_name: rule.name.clone(),
                        severity: rule.severity.clone(),
                        metric: rule.metric.clone(),
                        message: format!(
                            "TLS certificate issuance or renewal failed for {}: {error}",
                            certificate.host
                        ),
                        current_value: 1.0,
                        threshold: rule.threshold,
                        source: certificate.host.clone(),
                    });
                }
            }
            _ => {}
        }
    }
    alerts
}

fn evaluate_backup_rules(rules: &[AlertRule], failures: &[BackupFailure]) -> Vec<ActiveAlert> {
    let mut alerts = Vec::new();
    for rule in rules
        .iter()
        .filter(|rule| rule.enabled && rule.metric == AlertMetric::BackupFailure)
    {
        if !check_condition(1.0, &rule.condition, rule.threshold) {
            continue;
        }
        for failure in failures {
            let detail = backup_failure_summary(&failure.message);
            alerts.push(ActiveAlert {
                rule_id: rule.id.clone(),
                rule_name: rule.name.clone(),
                severity: rule.severity.clone(),
                metric: rule.metric.clone(),
                message: format!(
                    "Backup profile \"{}\" failed at {}: {detail}",
                    failure.profile_name, failure.timestamp
                ),
                current_value: 1.0,
                threshold: rule.threshold,
                source: failure.profile_id.clone(),
            });
        }
    }
    alerts
}

fn backup_failure_summary(message: &str) -> &str {
    let lines: Vec<_> = message.lines().collect();
    for marker in ["Caused by:", "Message:"] {
        for (index, line) in lines.iter().enumerate().rev() {
            if line.trim() == marker
                && let Some(detail) = lines[index + 1..]
                    .iter()
                    .find(|line| !line.trim().is_empty())
            {
                return detail.trim();
            }
        }
    }
    lines
        .iter()
        .find(|line| !line.trim().is_empty())
        .map_or("unknown error", |line| line.trim())
}

/// Minimal filesystem info for alert evaluation
#[derive(Debug)]
pub struct FsUsage {
    pub name: String,
    pub used_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug)]
pub struct CertificateHealth {
    pub host: String,
    pub expires_in_days: Option<i64>,
    pub renewal_error: Option<String>,
}

#[derive(Debug)]
pub struct BackupFailure {
    pub profile_id: String,
    pub profile_name: String,
    pub timestamp: String,
    pub message: String,
}

/// ATA SMART attribute IDs flagged as critical per Scrutiny's
/// metadata table (`github.com/AnalogJ/scrutiny`), derived from
/// Backblaze drive-stats failure-rate analysis. Each entry is
/// `(attribute_id, display_name)`; display_name is used in alert
/// messages so the operator gets a meaningful identifier instead of
/// just a number.
///
/// **Keep in sync with `webui/src/lib/smart_attribute_metadata.ts`** —
/// re-run `scripts/extract_smart_attribute_metadata.py` and update
/// both this list and the TS file together. The script extracts the
/// `critical: true` entries from upstream; this list is the matching
/// Rust copy.
///
/// For every attribute here, a non-zero raw value is the failure
/// signal: reallocated sectors, pending sectors, uncorrectable errors,
/// command timeouts — none should ever be non-zero on a healthy
/// drive. That's why the alert rule fires on `raw_value > 0` rather
/// than thresholding.
pub const CRITICAL_ATA_ATTRIBUTES: &[(u32, &str)] = &[
    (5, "Reallocated Sectors Count"),
    (10, "Spin Retry Count"),
    (184, "End-to-End Error"),
    (187, "Reported Uncorrectable Errors"),
    (188, "Command Timeout"),
    (196, "Reallocation Event Count"),
    (197, "Current Pending Sector Count"),
    (198, "Offline Uncorrectable Sector Count"),
    (201, "Soft Read Error Rate"),
];

/// Pick the critical SMART attributes (with raw values) the
/// `SmartAttribute` alert should evaluate for one drive. The router
/// calls this when building each [`DiskHealthSummary`].
///
/// Returns empty for two kinds of drive:
/// - **UNAVAILABLE SMART** — `attributes` is empty by construction
///   anyway, but the early-out skips the per-attribute scan.
/// - **non-rotational** (SSD / NVMe) — [`CRITICAL_ATA_ATTRIBUTES`] is
///   Backblaze *HDD* failure data, and the same attribute IDs carry
///   benign or vendor-specific values on solid-state drives. e.g. id
///   201 ("Soft Read Error Rate" on a disk) is a cumulative counter
///   reading in the trillions on Intel/other SATA SSDs, which
///   false-fired the "drive needs attention" alert (#503). Only
///   spinning disks (rotation_rate > 0) contribute. Pure; unit-tested.
pub fn collect_critical_ata_attrs(
    smart_status: &str,
    rotational: Option<bool>,
    attributes: &[nasty_common::metrics_types::SmartAttribute],
) -> Vec<(u32, i64)> {
    if smart_status == "UNAVAILABLE" || rotational != Some(true) {
        return Vec::new();
    }
    attributes
        .iter()
        .filter_map(|a| {
            CRITICAL_ATA_ATTRIBUTES
                .iter()
                .any(|(id, _)| *id == a.id)
                .then_some((a.id, a.raw_value))
        })
        .collect()
}

/// Minimal disk info for alert evaluation
#[derive(Debug)]
pub struct DiskHealthSummary {
    pub device: String,
    /// smartctl transport that reached this drive. Mirrors
    /// `DiskHealth::transport`. Required for alert source uniqueness:
    /// multiple physical drives behind a RAID controller share the same
    /// `device` path, so the (device, transport) pair is the actual
    /// physical-drive key.
    pub transport: Option<String>,
    pub temperature_c: Option<i32>,
    /// Matched against `AlertRule::disk_type` by temperature rules.
    pub disk_type: DiskType,
    pub health_passed: bool,
    /// Mirror of `DiskHealth::smart_status`. Carried into the summary so
    /// the `SmartHealth` alert rule can distinguish "FAILED" (alert) from
    /// "UNAVAILABLE" (don't alert — smartctl couldn't read SMART, that's
    /// not the same as a confirmed health failure).
    pub smart_status: String,
    /// Critical ATA SMART attributes with non-zero raw values, as
    /// `(attribute_id, raw_value)`. The router constructs this by
    /// filtering `DiskHealth::attributes` against
    /// `CRITICAL_ATA_ATTRIBUTES`. Empty on healthy drives, non-NVMe/
    /// non-SAS drives that don't carry ATA attributes, and on
    /// UNAVAILABLE drives. The `SmartAttribute` alert iterates this
    /// list and fires one alert per (drive, attribute) pair.
    pub critical_attrs_with_value: Vec<(u32, i64)>,
}

impl DiskHealthSummary {
    /// Display label for the (device, transport) pair, matching
    /// smartctl's own `info_name` convention (`/dev/sda [megaraid,0]`).
    /// Used as the alert `source` so megaraid-attached drives don't
    /// collapse to one alert per `/dev/sda`.
    pub fn label(&self) -> String {
        match &self.transport {
            Some(t) => format!("{} [{}]", self.device, t),
            None => self.device.clone(),
        }
    }
}

/// Kernel error data for alert evaluation.
#[derive(Debug, Default)]
pub struct KernelErrorAlert {
    /// Total error count since boot.
    pub total_count: u64,
    /// Category names that have errors.
    pub categories: Vec<String>,
}

/// bcachefs filesystem health for alert evaluation
#[derive(Debug)]
pub struct BcachefsHealth {
    pub fs_name: String,
    /// Mounted in degraded mode (missing devices)
    pub degraded: bool,
    /// Per-device state and error info
    pub devices: Vec<BcachefsDeviceHealth>,
    /// IO error counts from sysfs counters (read_errors + write_errors)
    pub io_error_count: u64,
    /// Whether a scrub found errors (from last scrub status)
    pub scrub_errors: bool,
    /// Whether reconcile has pending work but isn't making progress
    pub reconcile_stalled: bool,
}

#[derive(Debug)]
pub struct BcachefsDeviceHealth {
    pub path: String,
    /// Device state: "rw", "ro", "evacuating", "spare"
    pub state: String,
    /// Whether the device has IO errors reported in sysfs
    pub has_errors: bool,
}

/// One parsed `bcachefs reconcile status` snapshot, for stall tracking
/// (#487, #1019). A single snapshot can't tell a slow pass from a stuck
/// one, so the caller compares fingerprints across samples and only
/// declares a stall when the counters haven't moved for a full window.
#[derive(Debug, PartialEq, Eq)]
pub struct ReconcileSample {
    /// Fingerprint of the actionable work counters (`scan pending` plus
    /// every work row except the parked `pending:` row). `None` when there
    /// is nothing to stall on: no actionable work, or the thread is
    /// `waiting`.
    pub pending: Option<String>,
    /// The thread reported an actively-progressing state.
    pub active: bool,
}

/// Parse the raw `bcachefs reconcile status` text into a
/// [`ReconcileSample`]. Pure; unit-tested.
pub fn parse_reconcile_sample(raw: &str) -> ReconcileSample {
    let lower = raw.to_lowercase();
    let scan_pending_line = lower.lines().find(|l| l.contains("scan pending"));
    let scan_pending = scan_pending_line
        .and_then(|l| l.split_whitespace().last())
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(0)
        > 0;
    // Work rows look like `target:  204k  15.3M` (data, metadata). The
    // `pending:` row is work bcachefs parked because its target can't take
    // it; it's only retried on device add/resize/relabel, so it never drains
    // on its own and can't indicate a stall.
    let work_rows: Vec<&str> = lower
        .lines()
        .map(str::trim)
        .filter(|l| {
            let mut tokens = l.split_whitespace();
            matches!(tokens.next(), Some(key) if key.ends_with(':') && key != "pending:")
                && tokens.count() == 2
        })
        .collect();
    let work_pending = work_rows
        .iter()
        .any(|l| l.split_whitespace().skip(1).any(|n| n != "0"));
    // bcachefs only enters `waiting:` after a full pass found nothing it
    // could move (reconcile_wait); a stuck thread shows as processing.
    let waiting = lower
        .lines()
        .any(|l| l.trim().trim_end_matches(':') == "waiting");
    let pending = ((scan_pending || work_pending) && !waiting).then(|| {
        let mut fp = String::new();
        if let Some(l) = scan_pending_line {
            fp.push_str(l.trim());
            fp.push('\n');
        }
        fp.push_str(&work_rows.join("\n"));
        fp
    });
    // Anything bcachefs reports as in-flight counts as progressing —
    // the exact wording has shifted across versions, so accept all of
    // them rather than gating on one (`running` alone flagged actively
    // working pools as stalled, #487).
    let active = ["running", "working", "scanning"]
        .iter()
        .any(|s| lower.contains(s));
    ReconcileSample { pending, active }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AlertRuleUpdate {
    /// ID of the rule to update.
    pub id: String,
    /// New name for the rule (optional).
    #[serde(default)]
    pub name: Option<String>,
    /// Enable or disable the rule (optional).
    #[serde(default)]
    pub enabled: Option<bool>,
    /// New threshold value (optional).
    #[serde(default)]
    pub threshold: Option<f64>,
    /// New severity level (optional).
    #[serde(default)]
    pub severity: Option<AlertSeverity>,
}

fn root_free_gb() -> Option<f64> {
    statvfs_free_bytes("/").map(|b| b / 1_073_741_824.0)
}

/// Free bytes on the ESP, reported in MB. Returns None when /boot
/// isn't a separate mount or statvfs fails — in that case the alert
/// arm sees no value and no alert fires (a not-mounted /boot can't
/// "fill up", so silence is correct).
fn boot_free_mb() -> Option<f64> {
    statvfs_free_bytes("/boot").map(|b| b / 1_048_576.0)
}

fn statvfs_free_bytes(path: &str) -> Option<f64> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    // Use wide block counters even on 32-bit glibc.
    #[cfg(not(target_os = "linux"))]
    use libc::statvfs;
    #[cfg(target_os = "linux")]
    use libc::statvfs64 as statvfs;
    let path = CString::new(path).ok()?;
    let mut buf = MaybeUninit::<statvfs>::uninit();
    let ret = unsafe { statvfs(path.as_ptr(), buf.as_mut_ptr()) };
    if ret != 0 {
        return None;
    }
    let stat = unsafe { buf.assume_init() };
    Some(stat.f_bavail as f64 * stat.f_frsize as f64)
}

fn check_condition(value: f64, condition: &AlertCondition, threshold: f64) -> bool {
    match condition {
        AlertCondition::Above => value > threshold,
        AlertCondition::Below => value < threshold,
        AlertCondition::Equals => (value - threshold).abs() < 0.001,
    }
}

const HDD_TEMP_WARN_NAME: &str = "HDD temperature warning";
const HDD_TEMP_CRIT_NAME: &str = "HDD temperature critical";

/// Before #1081 the two temperature rules applied to every disk. Scope them
/// to HDDs where they still hold their shipped values (the SSD and NVMe
/// defaults are then backfilled); a rule the operator changed stays as is.
/// Returns whether anything changed.
fn scope_legacy_temperature_rules(rules: &mut [AlertRule]) -> bool {
    let mut changed = false;
    for rule in rules.iter_mut().filter(|r| r.disk_type.is_none()) {
        let (threshold, old_name, new_name) = match rule.id.as_str() {
            "disk-temp-warn" => (50.0, "Disk temperature warning", HDD_TEMP_WARN_NAME),
            "disk-temp-crit" => (60.0, "Disk temperature critical", HDD_TEMP_CRIT_NAME),
            _ => continue,
        };
        if rule.threshold != threshold {
            continue;
        }
        rule.disk_type = Some(DiskType::Hdd);
        if rule.name == old_name {
            rule.name = new_name.into();
        }
        changed = true;
    }
    changed
}

fn default_rules() -> Vec<AlertRule> {
    vec![
        AlertRule {
            id: "fs-usage-warn".into(),
            name: "Filesystem usage warning".into(),
            enabled: true,
            metric: AlertMetric::FsUsagePercent,
            condition: AlertCondition::Above,
            threshold: 80.0,
            severity: AlertSeverity::Warning,
            disk_type: None,
        },
        AlertRule {
            id: "fs-usage-crit".into(),
            name: "Filesystem usage critical".into(),
            enabled: true,
            metric: AlertMetric::FsUsagePercent,
            condition: AlertCondition::Above,
            threshold: 95.0,
            severity: AlertSeverity::Critical,
            disk_type: None,
        },
        AlertRule {
            id: "disk-temp-warn".into(),
            name: HDD_TEMP_WARN_NAME.into(),
            enabled: true,
            metric: AlertMetric::DiskTemperature,
            condition: AlertCondition::Above,
            threshold: 50.0,
            severity: AlertSeverity::Warning,
            disk_type: Some(DiskType::Hdd),
        },
        AlertRule {
            id: "disk-temp-crit".into(),
            name: HDD_TEMP_CRIT_NAME.into(),
            enabled: true,
            metric: AlertMetric::DiskTemperature,
            condition: AlertCondition::Above,
            threshold: 60.0,
            severity: AlertSeverity::Critical,
            disk_type: Some(DiskType::Hdd),
        },
        AlertRule {
            id: "ssd-temp-warn".into(),
            name: "SSD temperature warning".into(),
            enabled: true,
            metric: AlertMetric::DiskTemperature,
            condition: AlertCondition::Above,
            threshold: 60.0,
            severity: AlertSeverity::Warning,
            disk_type: Some(DiskType::Ssd),
        },
        AlertRule {
            id: "ssd-temp-crit".into(),
            name: "SSD temperature critical".into(),
            enabled: true,
            metric: AlertMetric::DiskTemperature,
            condition: AlertCondition::Above,
            threshold: 70.0,
            severity: AlertSeverity::Critical,
            disk_type: Some(DiskType::Ssd),
        },
        AlertRule {
            id: "nvme-temp-warn".into(),
            name: "NVMe temperature warning".into(),
            enabled: true,
            metric: AlertMetric::DiskTemperature,
            condition: AlertCondition::Above,
            threshold: 70.0,
            severity: AlertSeverity::Warning,
            disk_type: Some(DiskType::Nvme),
        },
        AlertRule {
            id: "nvme-temp-crit".into(),
            name: "NVMe temperature critical".into(),
            enabled: true,
            metric: AlertMetric::DiskTemperature,
            condition: AlertCondition::Above,
            threshold: 80.0,
            severity: AlertSeverity::Critical,
            disk_type: Some(DiskType::Nvme),
        },
        AlertRule {
            id: "smart-health".into(),
            name: "SMART health failure".into(),
            enabled: true,
            metric: AlertMetric::SmartHealth,
            condition: AlertCondition::Equals,
            threshold: 1.0,
            severity: AlertSeverity::Critical,
            disk_type: None,
        },
        AlertRule {
            // Threshold 0 = fire on any non-zero raw value. Operators
            // who already run drives with a handful of reallocated
            // sectors and don't want to be woken up can raise this.
            // Condition is `Above` rather than `Equals` because we
            // want the alert to *keep firing* as the counter grows,
            // not just at the threshold boundary.
            id: "smart-attribute".into(),
            name: "SMART critical attribute non-zero".into(),
            enabled: true,
            metric: AlertMetric::SmartAttribute,
            condition: AlertCondition::Above,
            threshold: 0.0,
            severity: AlertSeverity::Warning,
            disk_type: None,
        },
        AlertRule {
            id: "memory-warn".into(),
            name: "Memory usage warning".into(),
            enabled: true,
            metric: AlertMetric::MemoryUsagePercent,
            condition: AlertCondition::Above,
            threshold: 90.0,
            severity: AlertSeverity::Warning,
            disk_type: None,
        },
        AlertRule {
            id: "cpu-load-warn".into(),
            name: "CPU load warning".into(),
            enabled: true,
            metric: AlertMetric::CpuLoadPercent,
            condition: AlertCondition::Above,
            threshold: 90.0,
            severity: AlertSeverity::Warning,
            disk_type: None,
        },
        // bcachefs health (always-on, threshold not used)
        AlertRule {
            id: "bcachefs-degraded".into(),
            name: "bcachefs degraded (missing device)".into(),
            enabled: true,
            metric: AlertMetric::BcachefsDegraded,
            condition: AlertCondition::Equals,
            threshold: 1.0,
            severity: AlertSeverity::Critical,
            disk_type: None,
        },
        AlertRule {
            id: "bcachefs-device-state".into(),
            name: "bcachefs device not read-write".into(),
            enabled: true,
            metric: AlertMetric::BcachefsDeviceState,
            condition: AlertCondition::Equals,
            threshold: 1.0,
            severity: AlertSeverity::Warning,
            disk_type: None,
        },
        AlertRule {
            id: "bcachefs-device-errors".into(),
            name: "bcachefs device IO errors".into(),
            enabled: true,
            metric: AlertMetric::BcachefsDeviceError,
            condition: AlertCondition::Equals,
            threshold: 1.0,
            severity: AlertSeverity::Critical,
            disk_type: None,
        },
        AlertRule {
            id: "bcachefs-io-errors".into(),
            name: "bcachefs filesystem IO errors".into(),
            enabled: true,
            metric: AlertMetric::BcachefsIOErrors,
            condition: AlertCondition::Above,
            threshold: 0.0,
            severity: AlertSeverity::Critical,
            disk_type: None,
        },
        AlertRule {
            id: "bcachefs-scrub-errors".into(),
            name: "bcachefs scrub found corruption".into(),
            enabled: true,
            metric: AlertMetric::BcachefsScrubErrors,
            condition: AlertCondition::Equals,
            threshold: 1.0,
            severity: AlertSeverity::Critical,
            disk_type: None,
        },
        AlertRule {
            id: "bcachefs-reconcile-stalled".into(),
            name: "bcachefs reconcile stalled".into(),
            enabled: true,
            metric: AlertMetric::BcachefsReconcileStalled,
            condition: AlertCondition::Equals,
            threshold: 1.0,
            severity: AlertSeverity::Warning,
            disk_type: None,
        },
        // Root partition space
        AlertRule {
            id: "root-disk-low".into(),
            name: "Root partition low on space".into(),
            enabled: true,
            metric: AlertMetric::RootDiskFreeGb,
            condition: AlertCondition::Below,
            threshold: 10.0,
            severity: AlertSeverity::Warning,
            disk_type: None,
        },
        AlertRule {
            id: "root-disk-crit".into(),
            name: "Root partition critically low".into(),
            enabled: true,
            metric: AlertMetric::RootDiskFreeGb,
            condition: AlertCondition::Below,
            threshold: 3.0,
            severity: AlertSeverity::Critical,
            disk_type: None,
        },
        // /boot (ESP) space. Each kernel+initrd pair is roughly 50 MB;
        // when the ESP is under 100 MB free the next system update is
        // at real risk of failing in switch-to-configuration's bootloader
        // install step. 30 MB is "you got a build through but barely" —
        // upgrade to critical so the user fixes it before the next try.
        AlertRule {
            id: "boot-disk-low".into(),
            name: "/boot partition low on space".into(),
            enabled: true,
            metric: AlertMetric::BootDiskFreeMb,
            condition: AlertCondition::Below,
            threshold: 100.0,
            severity: AlertSeverity::Warning,
            disk_type: None,
        },
        AlertRule {
            id: "boot-disk-crit".into(),
            name: "/boot partition critically low".into(),
            enabled: true,
            metric: AlertMetric::BootDiskFreeMb,
            condition: AlertCondition::Below,
            threshold: 30.0,
            severity: AlertSeverity::Critical,
            disk_type: None,
        },
        AlertRule {
            id: "certificate-expiry-warn".into(),
            name: "TLS certificate expiring soon".into(),
            enabled: true,
            metric: AlertMetric::CertificateExpiryDays,
            condition: AlertCondition::Below,
            threshold: 31.0,
            severity: AlertSeverity::Warning,
            disk_type: None,
        },
        AlertRule {
            id: "certificate-expiry-crit".into(),
            name: "TLS certificate expiry critical".into(),
            enabled: true,
            metric: AlertMetric::CertificateExpiryDays,
            condition: AlertCondition::Below,
            threshold: 8.0,
            severity: AlertSeverity::Critical,
            disk_type: None,
        },
        AlertRule {
            id: "certificate-renewal-failure".into(),
            name: "TLS certificate renewal failed".into(),
            enabled: true,
            metric: AlertMetric::CertificateRenewalFailure,
            condition: AlertCondition::Equals,
            threshold: 1.0,
            severity: AlertSeverity::Critical,
            disk_type: None,
        },
        AlertRule {
            id: "backup-failure".into(),
            name: "Backup failed".into(),
            enabled: true,
            metric: AlertMetric::BackupFailure,
            condition: AlertCondition::Equals,
            threshold: 1.0,
            severity: AlertSeverity::Warning,
            disk_type: None,
        },
        // Kernel error monitoring
        AlertRule {
            id: "kernel-errors".into(),
            name: "Kernel errors detected".into(),
            enabled: true,
            metric: AlertMetric::KernelErrors,
            condition: AlertCondition::Above,
            threshold: 0.0,
            severity: AlertSeverity::Warning,
            disk_type: None,
        },
    ]
}

fn uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

async fn load_state() -> AlertState {
    nasty_common::load_singleton_or_recover(STATE_PATH).await
}

async fn save_state(state: &AlertState) -> Result<(), std::io::Error> {
    use tokio::io::AsyncWriteExt;

    tokio::fs::create_dir_all(STATE_DIR).await?;
    let json = serde_json::to_vec_pretty(state).map_err(std::io::Error::other)?;
    let tmp_path = format!("{STATE_PATH}.tmp");
    let mut file = tokio::fs::File::create(&tmp_path).await?;
    file.write_all(&json).await?;
    file.sync_all().await?;
    drop(file);
    tokio::fs::rename(tmp_path, STATE_PATH).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SystemStats;
    use nasty_common::metrics_types::{CpuStats, MemoryStats};

    fn test_alert(value: f64) -> ActiveAlert {
        ActiveAlert {
            rule_id: "smart-attribute".into(),
            rule_name: "SMART attribute warning".into(),
            severity: AlertSeverity::Warning,
            metric: AlertMetric::SmartAttribute,
            message: "SMART attribute is non-zero".into(),
            current_value: value,
            threshold: 0.0,
            source: "/dev/sda#5".into(),
        }
    }

    #[test]
    fn legacy_alert_state_deserializes_without_occurrences() {
        let state: AlertState = serde_json::from_str(r#"{"rules":[]}"#).unwrap();
        assert!(state.active_instances.is_empty());
    }

    #[test]
    fn acknowledgement_survives_value_changes_and_resets_after_resolution() {
        let cpu = |value| ActiveAlert {
            rule_id: "cpu-high".into(),
            metric: AlertMetric::CpuLoadPercent,
            source: "system".into(),
            ..test_alert(value)
        };
        let (mut instances, first) = reconcile_instances(&[], vec![cpu(1.0)], |_| true);
        let first_id = first[0].instance_id.clone();
        mark_acknowledged(
            &mut instances,
            &first_id,
            "operator",
            "2026-08-05T00:00:00Z",
        )
        .unwrap();

        let (instances, continuing) = reconcile_instances(&instances, vec![cpu(2.0)], |_| true);
        assert_eq!(continuing[0].instance_id, first_id);
        assert!(continuing[0].acknowledged);
        assert_eq!(continuing[0].acknowledged_by.as_deref(), Some("operator"));
        assert_eq!(continuing[0].current_value, 2.0);

        let (instances, resolved) = reconcile_instances(&instances, Vec::new(), |_| true);
        assert!(instances.is_empty());
        assert!(resolved.is_empty());

        let (_, recurrence) = reconcile_instances(&instances, vec![cpu(3.0)], |_| true);
        assert_ne!(recurrence[0].instance_id, first_id);
        assert!(!recurrence[0].acknowledged);
    }

    #[test]
    fn acknowledged_smart_counter_alerts_again_when_it_grows() {
        let (mut instances, first) = reconcile_instances(&[], vec![test_alert(8.0)], |_| true);
        let first_id = first[0].instance_id.clone();
        mark_acknowledged(&mut instances, &first_id, "operator", "now").unwrap();

        // Unchanged: stays acknowledged.
        let (instances, same) = reconcile_instances(&instances, vec![test_alert(8.0)], |_| true);
        assert_eq!(same[0].instance_id, first_id);
        assert!(same[0].acknowledged);

        // Grown: a new occurrence that needs acknowledging again.
        let (instances, grown) = reconcile_instances(&instances, vec![test_alert(9.0)], |_| true);
        assert_ne!(grown[0].instance_id, first_id);
        assert!(!grown[0].acknowledged);
        assert_eq!(instances.len(), 1);

        // While unacknowledged, growth keeps the same occurrence.
        let (_, still) = reconcile_instances(&instances, vec![test_alert(12.0)], |_| true);
        assert_eq!(still[0].instance_id, grown[0].instance_id);
    }

    #[test]
    fn later_backup_failure_starts_a_new_occurrence() {
        let mut first_alert = test_alert(1.0);
        first_alert.rule_id = "backup-failure".into();
        first_alert.metric = AlertMetric::BackupFailure;
        first_alert.source = "profile-a".into();
        first_alert.message = "Backup failed at 2026-09-03T20:42:11Z".into();
        let (mut instances, first) = reconcile_instances(&[], vec![first_alert.clone()], |_| true);
        mark_acknowledged(&mut instances, &first[0].instance_id, "operator", "now").unwrap();

        first_alert.message = "Backup failed at 2026-09-04T20:42:11Z".into();
        let (_, later) = reconcile_instances(&instances, vec![first_alert], |_| true);

        assert_ne!(later[0].instance_id, first[0].instance_id);
        assert!(!later[0].acknowledged);
    }

    #[test]
    fn acknowledgement_is_idempotent_and_rejects_stale_ids() {
        let (mut instances, occurrences) =
            reconcile_instances(&[], vec![test_alert(1.0)], |_| true);
        let id = &occurrences[0].instance_id;
        let first = mark_acknowledged(&mut instances, id, "alice", "first").unwrap();
        let second = mark_acknowledged(&mut instances, id, "bob", "second").unwrap();
        assert_eq!(first.acknowledged_at, "first");
        assert_eq!(second.acknowledged_at, "first");
        assert_eq!(second.acknowledged_by, "alice");
        assert!(mark_acknowledged(&mut instances, "stale", "alice", "now").is_err());
    }

    #[test]
    fn incomplete_evaluation_preserves_missing_occurrences() {
        let (mut instances, occurrences) =
            reconcile_instances(&[], vec![test_alert(1.0)], |_| true);
        let id = occurrences[0].instance_id.clone();
        mark_acknowledged(&mut instances, &id, "alice", "now").unwrap();

        let (preserved, visible) = reconcile_instances(&instances, Vec::new(), |_| false);
        assert_eq!(preserved.len(), 1);
        assert_eq!(visible[0].instance_id, id);
        assert!(visible[0].acknowledged);
    }

    #[test]
    fn incomplete_family_does_not_prevent_unrelated_resolution() {
        let mut cpu = test_alert(90.0);
        cpu.rule_id = "cpu-high".into();
        cpu.metric = AlertMetric::CpuLoadPercent;
        cpu.source = "system".into();
        let (instances, _) = reconcile_instances(&[], vec![test_alert(1.0), cpu], |_| true);

        let (preserved, visible) = reconcile_instances(&instances, Vec::new(), |alert| {
            alert.metric != AlertMetric::SmartAttribute
        });

        assert_eq!(preserved.len(), 1);
        assert_eq!(visible[0].source, "/dev/sda#5");
    }

    #[test]
    fn incomplete_resource_does_not_prevent_peer_resolution() {
        let mut other_disk = test_alert(2.0);
        other_disk.source = "/dev/sdb#5".into();
        let (instances, _) = reconcile_instances(&[], vec![test_alert(1.0), other_disk], |_| true);

        let (preserved, visible) = reconcile_instances(&instances, Vec::new(), |alert| {
            !alert.source.starts_with("/dev/sda#")
        });

        assert_eq!(preserved.len(), 1);
        assert_eq!(visible[0].source, "/dev/sda#5");
    }

    #[test]
    fn persisted_acknowledgement_survives_reload() {
        let (mut instances, occurrences) =
            reconcile_instances(&[], vec![test_alert(1.0)], |_| true);
        mark_acknowledged(&mut instances, &occurrences[0].instance_id, "alice", "now").unwrap();
        let state = AlertState {
            rules: Vec::new(),
            active_instances: instances,
            dirty: false,
        };

        let loaded: AlertState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        let (_, visible) =
            reconcile_instances(&loaded.active_instances, vec![test_alert(1.0)], |_| true);

        assert!(visible[0].acknowledged);
        assert_eq!(visible[0].acknowledged_by.as_deref(), Some("alice"));
    }

    // ── reconcile stall sampling (#487) ────────────────────────

    /// `bcachefs reconcile status` from #1019 with the thread state and
    /// `target`/`pending` rows substituted.
    fn reconcile_status(state: &str, target: &str, pending: &str) -> String {
        format!(
            "Scan pending:     0\n                  data  metadata\n  replicas:          0         0\n  checksum:          0         0\n  target:   {target}\n  high_priority:     0         0\n  pending:  {pending}\n  stripes:           0         0\n\n{state}\n\nReconcile thread backtrace:\n  [<0>] do_reconcile+0x10c3/0x1100 [bcachefs]\n"
        )
    }

    const RECONCILE_WAITING: &str = "waiting:\nio wait duration:      7.45G\nio wait remaining:     7.42G\nduration waited:       24 h";
    const RECONCILE_PROCESSING: &str = "processing reconcile_work normal: 12%";

    #[test]
    fn reconcile_sample_no_pending_work() {
        let s = parse_reconcile_sample(&reconcile_status(RECONCILE_PROCESSING, "0 0", "0 0"));
        assert_eq!(s.pending, None);
    }

    #[test]
    fn reconcile_sample_waiting_is_never_a_stall_candidate() {
        // #1019: idle pool, parked metadata and a little target work, thread
        // waiting on the write I/O clock.
        let s = parse_reconcile_sample(&reconcile_status(
            RECONCILE_WAITING,
            "204k 15.3M",
            "0 8.26G",
        ));
        assert_eq!(s.pending, None);
    }

    #[test]
    fn reconcile_sample_parked_work_alone_is_not_pending() {
        let s = parse_reconcile_sample(&reconcile_status(RECONCILE_PROCESSING, "0 0", "0 8.26G"));
        assert_eq!(s.pending, None);
    }

    #[test]
    fn reconcile_sample_actionable_work_while_processing_is_tracked() {
        let s =
            parse_reconcile_sample(&reconcile_status(RECONCILE_PROCESSING, "204k 15.3M", "0 0"));
        assert!(s.pending.is_some());
        assert!(!s.active);
    }

    #[test]
    fn reconcile_sample_working_counts_as_active() {
        // `working`/`scanning` never matched the old `running`-only
        // check, flagging actively-progressing pools as stalled.
        for state in ["working", "scanning", "running"] {
            let s = parse_reconcile_sample(&reconcile_status(state, "12G 0", "0 0"));
            assert!(s.active, "{state} must count as active");
        }
    }

    #[test]
    fn reconcile_sample_fingerprint_tracks_actionable_counters_only() {
        let sample = |target, pending| {
            parse_reconcile_sample(&reconcile_status(RECONCILE_PROCESSING, target, pending)).pending
        };
        let a = sample("12G 0", "0 1G");
        assert_ne!(
            a,
            sample("11G 0", "0 1G"),
            "progress must change the fingerprint"
        );
        assert_eq!(
            a,
            sample("12G 0", "0 1G"),
            "same counters, same fingerprint"
        );
        assert_eq!(a, sample("12G 0", "0 2G"), "parked work is not progress");
    }

    #[test]
    fn reconcile_sample_scan_pending_counts_as_pending() {
        let s = parse_reconcile_sample("Scan pending:     3\n  pending:  0 0\nprocessing\n");
        assert!(s.pending.is_some());
    }

    fn rule(metric: AlertMetric, condition: AlertCondition, threshold: f64) -> AlertRule {
        AlertRule {
            id: "r".to_string(),
            name: "rule".to_string(),
            enabled: true,
            metric,
            condition,
            threshold,
            severity: AlertSeverity::Warning,
            disk_type: None,
        }
    }

    fn zero_stats() -> SystemStats {
        SystemStats {
            cpu: CpuStats {
                count: 0,
                load_1: 0.0,
                load_5: 0.0,
                load_15: 0.0,
                temp_c: None,
                freq_mhz: None,
                governor: None,
            },
            memory: MemoryStats {
                total_bytes: 0,
                used_bytes: 0,
                available_bytes: 0,
                swap_total_bytes: 0,
                swap_used_bytes: 0,
                bcachefs_btree_cache_bytes: None,
            },
            network: vec![],
            disk_io: vec![],
        }
    }

    fn run(rules: &[AlertRule], stats: &SystemStats) -> Vec<ActiveAlert> {
        evaluate_rules(
            rules,
            stats,
            &[],
            &[],
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        )
    }

    // ── check_condition ────────────────────────────────────────────

    #[test]
    fn check_condition_above() {
        assert!(check_condition(91.0, &AlertCondition::Above, 90.0));
        assert!(!check_condition(90.0, &AlertCondition::Above, 90.0));
        assert!(!check_condition(89.9, &AlertCondition::Above, 90.0));
    }

    #[test]
    fn check_condition_below() {
        assert!(check_condition(2.9, &AlertCondition::Below, 3.0));
        assert!(!check_condition(3.0, &AlertCondition::Below, 3.0));
        assert!(!check_condition(3.1, &AlertCondition::Below, 3.0));
    }

    #[test]
    fn check_condition_equals_uses_float_tolerance() {
        assert!(check_condition(1.0, &AlertCondition::Equals, 1.0));
        assert!(check_condition(1.0005, &AlertCondition::Equals, 1.0));
        assert!(!check_condition(1.01, &AlertCondition::Equals, 1.0));
    }

    // ── evaluate_rules: dispatch / disable ─────────────────────────

    #[test]
    fn evaluate_rules_skips_disabled_rules() {
        let mut r = rule(AlertMetric::FsUsagePercent, AlertCondition::Above, 80.0);
        r.enabled = false;
        let fs = vec![FsUsage {
            name: "tank".into(),
            used_bytes: 95,
            total_bytes: 100,
        }];
        let alerts = evaluate_rules(
            &[r],
            &zero_stats(),
            &fs,
            &[],
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert!(alerts.is_empty());
    }

    // ── evaluate_rules: per-metric ─────────────────────────────────

    #[test]
    fn evaluate_rules_fs_usage_fires_above_threshold_and_skips_zero_total() {
        let r = rule(AlertMetric::FsUsagePercent, AlertCondition::Above, 80.0);
        let fs = vec![
            FsUsage {
                name: "tank".into(),
                used_bytes: 90,
                total_bytes: 100,
            },
            FsUsage {
                name: "empty".into(),
                used_bytes: 0,
                total_bytes: 0, // skipped
            },
        ];
        let alerts = evaluate_rules(
            &[r],
            &zero_stats(),
            &fs,
            &[],
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].source, "tank");
        assert!((alerts[0].current_value - 90.0).abs() < 0.001);
    }

    #[test]
    fn evaluate_rules_cpu_load_normalises_by_core_count() {
        // load_1=4 on 8 cores → 50% — below threshold 90 → no fire.
        let r = rule(AlertMetric::CpuLoadPercent, AlertCondition::Above, 90.0);
        let rules = std::slice::from_ref(&r);
        let mut s = zero_stats();
        s.cpu.count = 8;
        s.cpu.load_1 = 4.0;
        assert!(run(rules, &s).is_empty());
        // load_1=8 on 8 cores → 100% — fires.
        s.cpu.load_1 = 8.0;
        let alerts = run(rules, &s);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].source, "cpu");
    }

    #[test]
    fn evaluate_rules_memory_fires_above_threshold() {
        let r = rule(AlertMetric::MemoryUsagePercent, AlertCondition::Above, 90.0);
        let mut s = zero_stats();
        s.memory.total_bytes = 100;
        s.memory.used_bytes = 95;
        let alerts = run(&[r], &s);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].source, "memory");
    }

    #[test]
    fn evaluate_rules_swap_skipped_when_swap_total_zero() {
        let r = rule(AlertMetric::SwapUsagePercent, AlertCondition::Above, 0.0);
        let s = zero_stats();
        assert!(run(&[r], &s).is_empty());
    }

    #[test]
    fn evaluate_rules_disk_temperature_fires_per_disk_with_value() {
        let r = rule(AlertMetric::DiskTemperature, AlertCondition::Above, 50.0);
        let disks = vec![
            DiskHealthSummary {
                device: "sda".into(),
                transport: None,
                temperature_c: Some(60),
                disk_type: DiskType::Hdd,
                health_passed: true,
                smart_status: "PASSED".into(),
                critical_attrs_with_value: Vec::new(),
            },
            DiskHealthSummary {
                device: "sdb".into(),
                transport: None,
                temperature_c: None, // skipped
                disk_type: DiskType::Hdd,
                health_passed: true,
                smart_status: "PASSED".into(),
                critical_attrs_with_value: Vec::new(),
            },
            DiskHealthSummary {
                device: "sdc".into(),
                transport: None,
                temperature_c: Some(45), // below threshold
                disk_type: DiskType::Hdd,
                health_passed: true,
                smart_status: "PASSED".into(),
                critical_attrs_with_value: Vec::new(),
            },
        ];
        let alerts = evaluate_rules(
            &[r],
            &zero_stats(),
            &[],
            &disks,
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].source, "sda");
    }

    #[test]
    fn default_temperature_rules_use_each_disk_type_limits() {
        // An NVMe at 65°C is routine; the same reading on an HDD is critical.
        let disk = |device: &str, disk_type| DiskHealthSummary {
            device: device.into(),
            transport: None,
            temperature_c: Some(65),
            disk_type,
            health_passed: true,
            smart_status: "PASSED".into(),
            critical_attrs_with_value: Vec::new(),
        };
        let disks = [
            disk("sda", DiskType::Hdd),
            disk("sdb", DiskType::Ssd),
            disk("nvme0", DiskType::Nvme),
        ];
        let rules: Vec<_> = default_rules()
            .into_iter()
            .filter(|r| r.metric == AlertMetric::DiskTemperature)
            .collect();
        let alerts = evaluate_rules(
            &rules,
            &zero_stats(),
            &[],
            &disks,
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        let fired: Vec<_> = alerts
            .iter()
            .map(|a| (a.source.as_str(), a.rule_id.as_str()))
            .collect();
        assert_eq!(
            fired,
            [
                ("sda", "disk-temp-warn"),
                ("sda", "disk-temp-crit"),
                ("sdb", "ssd-temp-warn"),
            ]
        );
    }

    #[test]
    fn legacy_temperature_rules_scope_to_hdd_unless_changed() {
        let mut rules = default_rules();
        for r in &mut rules {
            r.disk_type = None;
        }
        rules[2].name = "Disk temperature warning".into();
        rules[3].threshold = 65.0; // operator-tuned crit stays global
        assert_eq!(rules[2].id, "disk-temp-warn");
        assert_eq!(rules[3].id, "disk-temp-crit");
        assert!(scope_legacy_temperature_rules(&mut rules));
        assert_eq!(rules[2].disk_type, Some(DiskType::Hdd));
        assert_eq!(rules[2].name, HDD_TEMP_WARN_NAME);
        assert_eq!(rules[3].disk_type, None);
        assert!(!scope_legacy_temperature_rules(&mut rules));
    }

    #[test]
    fn disk_type_from_smart_defaults_unknown_to_hdd() {
        assert_eq!(DiskType::from_smart(true, None), DiskType::Nvme);
        assert_eq!(DiskType::from_smart(false, Some(false)), DiskType::Ssd);
        assert_eq!(DiskType::from_smart(false, Some(true)), DiskType::Hdd);
        assert_eq!(DiskType::from_smart(false, None), DiskType::Hdd);
    }

    #[test]
    fn evaluate_rules_smart_health_fires_only_on_failure() {
        let r = rule(AlertMetric::SmartHealth, AlertCondition::Equals, 1.0);
        let disks = vec![
            DiskHealthSummary {
                device: "sda".into(),
                transport: None,
                temperature_c: None,
                disk_type: DiskType::Hdd,
                health_passed: true,
                smart_status: "PASSED".into(),
                critical_attrs_with_value: Vec::new(),
            },
            DiskHealthSummary {
                device: "sdb".into(),
                transport: None,
                temperature_c: None,
                disk_type: DiskType::Hdd,
                health_passed: false,
                smart_status: "FAILED".into(),
                critical_attrs_with_value: Vec::new(),
            },
        ];
        let alerts = evaluate_rules(
            &[r],
            &zero_stats(),
            &[],
            &disks,
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].source, "sdb");
    }

    #[test]
    fn evaluate_rules_smart_health_distinguishes_drives_behind_raid_controller() {
        // Two physical drives behind a single MegaRAID controller share
        // the same block device path (/dev/sda) but have distinct
        // smartctl transport flags. If the alert source were just
        // `device`, a single failing drive would dedupe with the
        // healthy one and the operator would lose which slot is bad.
        // The `(device, transport)` pair must produce distinct alert
        // sources.
        let r = rule(AlertMetric::SmartHealth, AlertCondition::Equals, 1.0);
        let disks = vec![
            DiskHealthSummary {
                device: "/dev/sda".into(),
                transport: Some("megaraid,0".into()),
                temperature_c: None,
                disk_type: DiskType::Hdd,
                health_passed: false,
                smart_status: "FAILED".into(),
                critical_attrs_with_value: Vec::new(),
            },
            DiskHealthSummary {
                device: "/dev/sda".into(),
                transport: Some("megaraid,1".into()),
                temperature_c: None,
                disk_type: DiskType::Hdd,
                health_passed: false,
                smart_status: "FAILED".into(),
                critical_attrs_with_value: Vec::new(),
            },
        ];
        let alerts = evaluate_rules(
            &[r],
            &zero_stats(),
            &[],
            &disks,
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert_eq!(alerts.len(), 2);
        assert_eq!(alerts[0].source, "/dev/sda [megaraid,0]");
        assert_eq!(alerts[1].source, "/dev/sda [megaraid,1]");
    }

    #[test]
    fn evaluate_rules_smart_health_skips_unavailable_disks() {
        // Regression for #349: disks with smart_status="UNAVAILABLE"
        // (smartctl couldn't read SMART — USB-SATA bridge that needs
        // -d sat, controller that doesn't proxy SMART, fresh disk
        // before kernel finished initializing) carry health_passed=false
        // by construction, but that's "unknown" not "FAILED". The
        // SmartHealth rule must not fire on them.
        let r = rule(AlertMetric::SmartHealth, AlertCondition::Equals, 1.0);
        let disks = vec![DiskHealthSummary {
            device: "sdb".into(),
            transport: None,
            temperature_c: None,
            disk_type: DiskType::Hdd,
            health_passed: false,
            smart_status: "UNAVAILABLE".into(),
            critical_attrs_with_value: Vec::new(),
        }];
        let alerts = evaluate_rules(
            &[r],
            &zero_stats(),
            &[],
            &disks,
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert!(
            alerts.is_empty(),
            "UNAVAILABLE smart_status must not trigger SmartHealth alerts"
        );
    }

    #[test]
    fn collect_critical_attrs_skips_ssd_and_nvme() {
        use nasty_common::metrics_types::SmartAttribute;
        let attr = |id: u32, raw: i64| SmartAttribute {
            id,
            name: String::new(),
            value: 100,
            worst: 100,
            threshold: 0,
            raw_value: raw,
            failing: false,
        };
        // The #503 case: a SATA SSD (rotation_rate 0) with id 201
        // ("Soft Read Error Rate" on a disk) reading 1.4 trillion as a
        // benign vendor counter must NOT contribute.
        let ssd_attrs = vec![attr(201, 1_400_188_371_581), attr(5, 0)];
        assert!(
            collect_critical_ata_attrs("PASSED", Some(false), &ssd_attrs).is_empty(),
            "SSD (rotational=false) must not yield critical attrs"
        );
        // NVMe / unknown rotation → None → skipped.
        assert!(collect_critical_ata_attrs("PASSED", None, &ssd_attrs).is_empty());
        // A spinning disk with a real reallocated-sector count DOES.
        let hdd_attrs = vec![attr(5, 3), attr(9, 58314)];
        assert_eq!(
            collect_critical_ata_attrs("PASSED", Some(true), &hdd_attrs),
            vec![(5, 3)],
            "HDD critical attr id 5 should fire; non-critical id 9 should not"
        );
        // UNAVAILABLE SMART yields nothing even on a spinning disk.
        assert!(collect_critical_ata_attrs("UNAVAILABLE", Some(true), &hdd_attrs).is_empty());
    }

    #[test]
    fn evaluate_rules_smart_attribute_fires_only_on_non_zero_critical_attrs() {
        // The whole point of the metadata-driven alert: a drive can
        // accumulate reallocated sectors long before its overall
        // self-assessment trips. `health_passed=true` + non-zero
        // critical attribute = exactly the early-warning case the
        // new alert exists to catch.
        let r = rule(AlertMetric::SmartAttribute, AlertCondition::Above, 0.0);
        let disks = vec![
            DiskHealthSummary {
                device: "sda".into(),
                transport: None,
                temperature_c: None,
                disk_type: DiskType::Hdd,
                health_passed: true,
                smart_status: "PASSED".into(),
                // Healthy drive: empty critical-attr list.
                critical_attrs_with_value: Vec::new(),
            },
            DiskHealthSummary {
                device: "sdb".into(),
                transport: None,
                temperature_c: None,
                disk_type: DiskType::Hdd,
                health_passed: true, // SMART still says PASSED!
                smart_status: "PASSED".into(),
                // But attribute 5 (Reallocated Sectors) has a non-zero
                // raw value. This is the case the alert is for.
                critical_attrs_with_value: vec![(5, 7)],
            },
        ];
        let alerts = evaluate_rules(
            &[r],
            &zero_stats(),
            &[],
            &disks,
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert_eq!(alerts.len(), 1, "only the degrading drive fires");
        assert_eq!(alerts[0].source, "sdb#5");
        assert_eq!(alerts[0].current_value, 7.0);
        assert!(
            alerts[0].message.contains("Reallocated Sectors Count"),
            "message uses Scrutiny-normalized display name, got: {}",
            alerts[0].message
        );
        assert!(
            alerts[0].message.contains("(id 5)"),
            "message names the attribute id, got: {}",
            alerts[0].message
        );
    }

    #[test]
    fn evaluate_rules_smart_attribute_fires_per_attribute_on_same_drive() {
        // A drive accumulating multiple critical signals should
        // produce one alert per (drive, attribute) — operators
        // need to see which attributes are degrading. Source uses
        // `{label}#{id}` to keep them distinct in deduplication.
        let r = rule(AlertMetric::SmartAttribute, AlertCondition::Above, 0.0);
        let disks = vec![DiskHealthSummary {
            device: "/dev/sda".into(),
            transport: None,
            temperature_c: None,
            disk_type: DiskType::Hdd,
            health_passed: true,
            smart_status: "PASSED".into(),
            critical_attrs_with_value: vec![
                (5, 3),   // Reallocated Sectors
                (197, 2), // Pending Sectors
            ],
        }];
        let alerts = evaluate_rules(
            &[r],
            &zero_stats(),
            &[],
            &disks,
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert_eq!(alerts.len(), 2);
        let sources: Vec<&str> = alerts.iter().map(|a| a.source.as_str()).collect();
        assert!(sources.contains(&"/dev/sda#5"));
        assert!(sources.contains(&"/dev/sda#197"));
    }

    #[test]
    fn evaluate_rules_smart_attribute_respects_threshold() {
        // An operator running drives with a couple of reallocated
        // sectors they've been carrying for years can raise the
        // threshold so the alert only fires when the counter
        // *grows past* their tolerance. Threshold 5 = "alert when
        // raw_value > 5".
        let r = rule(AlertMetric::SmartAttribute, AlertCondition::Above, 5.0);
        let disks = vec![
            DiskHealthSummary {
                device: "sda".into(),
                transport: None,
                temperature_c: None,
                disk_type: DiskType::Hdd,
                health_passed: true,
                smart_status: "PASSED".into(),
                critical_attrs_with_value: vec![(5, 5)], // exactly at threshold
            },
            DiskHealthSummary {
                device: "sdb".into(),
                transport: None,
                temperature_c: None,
                disk_type: DiskType::Hdd,
                health_passed: true,
                smart_status: "PASSED".into(),
                critical_attrs_with_value: vec![(5, 6)], // one over
            },
        ];
        let alerts = evaluate_rules(
            &[r],
            &zero_stats(),
            &[],
            &disks,
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert_eq!(
            alerts.len(),
            1,
            "Above is strict — equal value should not fire"
        );
        assert_eq!(alerts[0].source, "sdb#5");
    }

    #[test]
    fn critical_attributes_list_matches_scrutiny_set() {
        // Pin the imported critical-attribute set to exactly Scrutiny's
        // current list. If upstream Scrutiny updates their table (new
        // Backblaze quarterly report → new flagged attributes), this
        // test fails and the operator is reminded to re-run
        // scripts/extract_smart_attribute_metadata.py and update both
        // CRITICAL_ATA_ATTRIBUTES here and the WebUI TS file.
        let ids: Vec<u32> = CRITICAL_ATA_ATTRIBUTES.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![5, 10, 184, 187, 188, 196, 197, 198, 201]);
    }

    fn bcachefs_health(devices: Vec<BcachefsDeviceHealth>) -> BcachefsHealth {
        BcachefsHealth {
            fs_name: "tank".into(),
            degraded: false,
            devices,
            io_error_count: 0,
            scrub_errors: false,
            reconcile_stalled: false,
        }
    }

    fn dev(path: &str, state: &str, has_errors: bool) -> BcachefsDeviceHealth {
        BcachefsDeviceHealth {
            path: path.into(),
            state: state.into(),
            has_errors,
        }
    }

    #[test]
    fn evaluate_rules_bcachefs_degraded() {
        let r = rule(AlertMetric::BcachefsDegraded, AlertCondition::Equals, 1.0);
        let mut h = bcachefs_health(vec![]);
        h.degraded = true;
        let alerts = evaluate_rules(
            &[r],
            &zero_stats(),
            &[],
            &[],
            &[h],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].source, "tank");
    }

    #[test]
    fn evaluate_rules_bcachefs_device_state_treats_spare_as_ok() {
        let r = rule(
            AlertMetric::BcachefsDeviceState,
            AlertCondition::Equals,
            1.0,
        );
        let h = bcachefs_health(vec![
            dev("/dev/sda", "rw", false),
            dev("/dev/sdb", "spare", false), // not an alert
            dev("/dev/sdc", "ro", false),    // alert
        ]);
        let alerts = evaluate_rules(
            &[r],
            &zero_stats(),
            &[],
            &[],
            &[h],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].source, "/dev/sdc");
    }

    #[test]
    fn evaluate_rules_bcachefs_device_error_fires_when_has_errors() {
        let r = rule(
            AlertMetric::BcachefsDeviceError,
            AlertCondition::Equals,
            1.0,
        );
        let h = bcachefs_health(vec![dev("/dev/sda", "rw", true)]);
        let alerts = evaluate_rules(
            &[r],
            &zero_stats(),
            &[],
            &[],
            &[h],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].source, "/dev/sda");
    }

    #[test]
    fn evaluate_rules_bcachefs_io_errors_above_zero() {
        let r = rule(AlertMetric::BcachefsIOErrors, AlertCondition::Above, 0.0);
        let mut h = bcachefs_health(vec![]);
        h.io_error_count = 7;
        let alerts = evaluate_rules(
            &[r],
            &zero_stats(),
            &[],
            &[],
            &[h],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert_eq!(alerts.len(), 1);
        assert!((alerts[0].current_value - 7.0).abs() < 0.001);
    }

    #[test]
    fn evaluate_rules_bcachefs_scrub_and_reconcile() {
        let scrub = rule(
            AlertMetric::BcachefsScrubErrors,
            AlertCondition::Equals,
            1.0,
        );
        let reconcile = rule(
            AlertMetric::BcachefsReconcileStalled,
            AlertCondition::Equals,
            1.0,
        );
        let mut h = bcachefs_health(vec![]);
        h.scrub_errors = true;
        h.reconcile_stalled = true;
        let alerts = evaluate_rules(
            &[scrub, reconcile],
            &zero_stats(),
            &[],
            &[],
            &[h],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert_eq!(alerts.len(), 2);
    }

    #[test]
    fn evaluate_rules_kernel_errors_includes_categories_in_message() {
        let r = rule(AlertMetric::KernelErrors, AlertCondition::Above, 0.0);
        let kernel_errors = KernelErrorAlert {
            total_count: 3,
            categories: vec!["mce".into(), "oom".into()],
        };
        let alerts = evaluate_rules(
            &[r],
            &zero_stats(),
            &[],
            &[],
            &[],
            &kernel_errors,
            DiskFreeSpace::default(),
        );
        assert_eq!(alerts.len(), 1);
        assert!(alerts[0].message.contains("mce"));
        assert!(alerts[0].message.contains("oom"));
    }

    #[test]
    fn evaluate_rules_root_disk_free_gb_fires_when_below_threshold() {
        let r = rule(AlertMetric::RootDiskFreeGb, AlertCondition::Below, 10.0);
        let rules = std::slice::from_ref(&r);
        let alerts = evaluate_rules(
            rules,
            &zero_stats(),
            &[],
            &[],
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace {
                root_free_gb: Some(5.0),
                boot_free_mb: None,
            },
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].source, "/");
        // None means "unknown" — no fire.
        let alerts = evaluate_rules(
            rules,
            &zero_stats(),
            &[],
            &[],
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert!(alerts.is_empty());
    }

    #[test]
    fn evaluate_rules_boot_disk_free_mb_fires_when_below_threshold() {
        let r = rule(AlertMetric::BootDiskFreeMb, AlertCondition::Below, 100.0);
        let rules = std::slice::from_ref(&r);
        let alerts = evaluate_rules(
            rules,
            &zero_stats(),
            &[],
            &[],
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace {
                root_free_gb: None,
                boot_free_mb: Some(20.0),
            },
        );
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].source, "/boot");
        assert!((alerts[0].current_value - 20.0).abs() < 0.001);
        assert!(alerts[0].message.contains("nasty-cleanup all"));
        // None means "/boot not statvfs'able" (e.g. not a separate
        // mount) — no fire, silence is correct.
        let alerts = evaluate_rules(
            rules,
            &zero_stats(),
            &[],
            &[],
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace::default(),
        );
        assert!(alerts.is_empty());
        // Above threshold — no fire.
        let alerts = evaluate_rules(
            rules,
            &zero_stats(),
            &[],
            &[],
            &[],
            &KernelErrorAlert::default(),
            DiskFreeSpace {
                root_free_gb: None,
                boot_free_mb: Some(150.0),
            },
        );
        assert!(alerts.is_empty());
    }

    #[test]
    fn certificate_expiry_rules_fire_per_host() {
        let warning = rule(
            AlertMetric::CertificateExpiryDays,
            AlertCondition::Below,
            30.0,
        );
        let certificates = vec![
            CertificateHealth {
                host: "nas.example.com".into(),
                expires_in_days: Some(12),
                renewal_error: None,
            },
            CertificateHealth {
                host: "healthy.example.com".into(),
                expires_in_days: Some(60),
                renewal_error: None,
            },
        ];
        let alerts = evaluate_certificate_rules(&[warning], &certificates);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].source, "nas.example.com");
        assert_eq!(alerts[0].current_value, 12.0);
    }

    #[test]
    fn certificate_renewal_failure_includes_caddy_error() {
        let failure = rule(
            AlertMetric::CertificateRenewalFailure,
            AlertCondition::Equals,
            1.0,
        );
        let certificates = vec![CertificateHealth {
            host: "nas.example.com".into(),
            expires_in_days: Some(5),
            renewal_error: Some("cloudflare: Invalid access token".into()),
        }];
        let alerts = evaluate_certificate_rules(&[failure], &certificates);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].source, "nas.example.com");
        assert!(alerts[0].message.contains("Invalid access token"));
    }

    #[test]
    fn backup_failure_rules_fire_per_profile_with_concise_message() {
        let failure = rule(AlertMetric::BackupFailure, AlertCondition::Equals, 1.0);
        let failures = vec![BackupFailure {
            profile_id: "offsite-id".into(),
            profile_name: "Offsite".into(),
            timestamp: "2026-09-03T20:42:11Z".into(),
            message: "Backup failed: rustic_core backend error\n\nMessage:\nBackoff failed\n\nCaused by:\nconnection refused\n\nBacktrace: hidden".into(),
        }];

        let alerts = evaluate_backup_rules(&[failure], &failures);

        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].source, "offsite-id");
        assert!(alerts[0].message.contains("Offsite"));
        assert!(alerts[0].message.contains("connection refused"));
        assert!(!alerts[0].message.contains("rustic_core"));
        assert!(!alerts[0].message.contains("Backtrace"));
    }

    // ── default_rules smoke ────────────────────────────────────────

    #[test]
    fn default_rules_have_unique_ids() {
        let rules = default_rules();
        assert!(!rules.is_empty());
        let mut ids: Vec<_> = rules.iter().map(|r| r.id.clone()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(
            ids.len(),
            rules.len(),
            "duplicate rule ids in default_rules"
        );
    }
}
