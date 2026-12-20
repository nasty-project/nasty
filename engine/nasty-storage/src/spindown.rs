//! Per-disk standby (spin-down) timeout for SATA hard disks.
//!
//! The timer lives in the drive and is set with `hdparm -S`. Drives forget it
//! when they lose power and offer no way to read it back, so NASty persists
//! the requested value and applies it again at every engine start.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tracing::{info, warn};

use crate::filesystem::BlockDevice;
use crate::io_scheduler::{atomic_write_json, resolve_device};

const STATE_PATH: &str = "/var/lib/nasty/spindown-timeouts.json";

/// Serializes timeout changes with each other and with the startup restore.
static MUTATION_LOCK: Mutex<()> = Mutex::const_new(());

/// Stable disk identity to timeout in minutes.
type Timeouts = BTreeMap<String, u32>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SpindownState {
    /// Whether the disk takes an ATA standby timer. SAS disks don't.
    pub supported: bool,
    /// Configured timeout in minutes, or `None` when NASty doesn't manage it.
    pub timeout_minutes: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct SpindownUpdate {
    /// A whole-disk path, partition path, or `/dev/disk/*` alias.
    pub path: String,
    /// Idle minutes before the disk spins down (10, 20, 30, 60, 120, or 300),
    /// or `None` to turn the timer off and stop managing it.
    pub timeout_minutes: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SpindownResult {
    /// Canonical whole-disk path.
    pub path: String,
    /// Stable identity used for persistence.
    pub stable_id: String,
    /// Durability of `stable_id`: `hardware`, `slot`, or `volatile`.
    pub id_kind: String,
    pub spindown: SpindownState,
}

/// `hdparm -S` value for an offered timeout. Values up to 240 count 5-second
/// steps; 241 to 251 count 30-minute steps.
fn standby_value(minutes: u32) -> Option<u8> {
    match minutes {
        10 => Some(120),
        20 => Some(240),
        30 => Some(241),
        60 => Some(242),
        120 => Some(244),
        300 => Some(250),
        _ => None,
    }
}

/// Spin-down state for a whole disk, or `None` when it has no platters to stop.
/// A disk with a saved timeout always reports it, so it can still be cleared.
pub(crate) fn state_for_disk(
    media: Option<&str>,
    native_interface: Option<&str>,
    vendor: Option<&str>,
    timeout_minutes: Option<u32>,
) -> Option<SpindownState> {
    let spinning = media == Some("hdd");
    if !spinning && timeout_minutes.is_none() {
        return None;
    }
    let sata = match native_interface {
        Some(interface) => interface == "sata",
        // The native interface comes from SMART, which may be off or not have
        // polled yet. SCSI-ATA translation reports every ATA disk's vendor as
        // "ATA", behind SAS HBAs too.
        None => vendor == Some("ATA"),
    };
    Some(SpindownState {
        supported: spinning && sata,
        timeout_minutes,
    })
}

/// Set or clear the standby timeout of a disk in `devices`.
pub async fn set(
    update: SpindownUpdate,
    devices: &[BlockDevice],
) -> Result<SpindownResult, String> {
    let value = match update.timeout_minutes {
        None => 0,
        Some(minutes) => standby_value(minutes).ok_or_else(|| {
            format!(
                "unsupported spin-down timeout of {minutes} minutes: expected 10, 20, 30, 60, 120, or 300"
            )
        })?,
    };

    let _guard = MUTATION_LOCK.lock().await;
    let path = resolve_device(&update.path).await?.path;
    let disk = devices
        .iter()
        .find(|device| device.dev_type == "disk" && device.path == path)
        .ok_or_else(|| format!("{path} is not a disk NASty can manage"))?;
    let (Some(stable_id), Some(id_kind)) = (disk.stable_id.clone(), disk.id_kind.clone()) else {
        return Err(format!("{path} has no identity to save a timeout under"));
    };
    let supported = disk.spindown.as_ref().is_some_and(|state| state.supported);
    let mut timeouts = load().await;

    match update.timeout_minutes {
        Some(minutes) => {
            if !supported {
                return Err(format!(
                    "{path} doesn't support a spin-down timeout; only SATA hard disks do"
                ));
            }
            apply(&path, value).await?;
            let previous = timeouts.insert(stable_id.clone(), minutes);
            if let Err(save_error) = atomic_write_json(STATE_PATH, &timeouts).await {
                let previous_value = previous.and_then(standby_value).unwrap_or(0);
                return Err(match apply(&path, previous_value).await {
                    Ok(()) => format!(
                        "persist spin-down timeout: {save_error}; restored the previous timeout"
                    ),
                    Err(rollback_error) => format!(
                        "persist spin-down timeout: {save_error}; additionally failed to restore the previous timeout: {rollback_error}"
                    ),
                });
            }
            info!("Set spin-down timeout for {path} (stable id '{stable_id}') to {minutes} min");
        }
        None => {
            // Forget the setting first: a disk that rejects the command must
            // not keep a timeout that can never be removed.
            if timeouts.remove(&stable_id).is_some() {
                atomic_write_json(STATE_PATH, &timeouts).await?;
            }
            if supported {
                apply(&path, value).await.map_err(|error| {
                    format!(
                        "removed the saved spin-down timeout, but {path} may keep its timer until it is power cycled: {error}"
                    )
                })?;
            }
            info!("Turned off spin-down timeout for {path} (stable id '{stable_id}')");
        }
    }

    Ok(SpindownResult {
        path,
        stable_id,
        id_kind,
        spindown: SpindownState {
            supported,
            timeout_minutes: update.timeout_minutes,
        },
    })
}

/// Whether a saved timeout should still be applied at startup. Skips disks
/// known to be unsupported, but not ones merely unclassified: SMART may not
/// have polled yet, and a USB bridge hides the `ATA` vendor of its SATA disk.
fn restorable(media: Option<&str>, native_interface: Option<&str>) -> bool {
    media == Some("hdd") && native_interface.is_none_or(|interface| interface == "sata")
}

/// Apply every saved timeout whose disk is present in `devices` and still
/// spins. Disks are handled concurrently because the command wakes a sleeping
/// disk, which takes seconds each. One failing disk never affects the others.
pub async fn restore(devices: &[BlockDevice]) {
    let _guard = MUTATION_LOCK.lock().await;
    let timeouts = load().await;
    if timeouts.is_empty() {
        return;
    }

    let mut matched = BTreeSet::new();
    let mut tasks = JoinSet::new();

    for device in devices.iter().filter(|device| device.dev_type == "disk") {
        let Some(stable_id) = device.stable_id.clone() else {
            continue;
        };
        let Some(&minutes) = timeouts.get(&stable_id) else {
            continue;
        };
        matched.insert(stable_id.clone());
        if !restorable(device.media.as_deref(), device.native_interface.as_deref()) {
            info!(
                "Not restoring spin-down timeout on {} (stable id '{stable_id}'): it no longer supports one",
                device.path
            );
            continue;
        }
        let Some(value) = standby_value(minutes) else {
            warn!("Ignoring invalid spin-down timeout of {minutes} min saved for '{stable_id}'");
            continue;
        };
        let path = device.path.clone();
        tasks.spawn(async move {
            match apply(&path, value).await {
                Ok(()) => info!(
                    "Restored spin-down timeout of {minutes} min on {path} (stable id '{stable_id}')"
                ),
                Err(error) => warn!("Spin-down restore failed for {path}: {error}"),
            }
        });
    }

    while let Some(result) = tasks.join_next().await {
        if let Err(error) = result {
            warn!("Spin-down restore task failed: {error}");
        }
    }
    for stable_id in timeouts.keys() {
        if !matched.contains(stable_id) {
            warn!("No block device found for spin-down timeout '{stable_id}'");
        }
    }
}

pub(crate) async fn load() -> Timeouts {
    nasty_common::load_singleton_or_recover(STATE_PATH).await
}

async fn apply(path: &str, value: u8) -> Result<(), String> {
    let value = value.to_string();
    let output = nasty_common::cmd::run("hdparm", &["-S", &value, path])
        .await
        .map_err(|error| format!("failed to spawn hdparm: {error}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(format!(
            "hdparm exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    if command_rejected(&stderr) {
        return Err(format!(
            "{path} rejected the standby timer: {}",
            stderr.trim()
        ));
    }
    Ok(())
}

/// hdparm can exit 0 after a bridge or disk refuses the ATA command, leaving
/// only a dump of the sense bytes. Sense key 5 is ILLEGAL REQUEST. Other dumps
/// come from controllers that run the command but return no ATA status.
fn command_rejected(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let Some((_, dump)) = line.split_once("bad/missing sense data, sb[]:") else {
            return false;
        };
        let bytes: Vec<u8> = dump
            .split_whitespace()
            .map_while(|byte| u8::from_str_radix(byte, 16).ok())
            .collect();
        let sense_key = match bytes.first().map(|code| code & 0x7f) {
            Some(0x70 | 0x71) => bytes.get(2),
            Some(0x72 | 0x73) => bytes.get(1),
            _ => None,
        };
        sense_key.is_some_and(|key| key & 0x0f == 0x05)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decode an `hdparm -S` value the way ATA drives do.
    fn decoded_minutes(value: u8) -> u32 {
        match value {
            1..=240 => u32::from(value) * 5 / 60,
            241..=251 => (u32::from(value) - 240) * 30,
            _ => panic!("{value} is not a plain timeout"),
        }
    }

    #[test]
    fn offered_timeouts_encode_to_the_same_duration() {
        for minutes in [10, 20, 30, 60, 120, 300] {
            assert_eq!(decoded_minutes(standby_value(minutes).unwrap()), minutes);
        }
        for minutes in [0, 1, 25, 600] {
            assert_eq!(standby_value(minutes), None, "{minutes}");
        }
    }

    #[test]
    fn only_spinning_disks_have_a_spindown_state() {
        assert_eq!(
            state_for_disk(Some("ssd"), Some("sata"), Some("ATA"), None),
            None
        );
        assert_eq!(state_for_disk(None, None, None, None), None);
    }

    #[test]
    fn support_follows_the_native_interface() {
        let supported = |interface, vendor| {
            state_for_disk(Some("hdd"), interface, vendor, None)
                .unwrap()
                .supported
        };
        assert!(supported(Some("sata"), Some("ATA")));
        // A USB bridge reports its own vendor for the SATA disk behind it.
        assert!(supported(Some("sata"), Some("WD")));
        assert!(!supported(Some("sas"), Some("SEAGATE")));
    }

    #[test]
    fn ata_vendor_identifies_sata_disks_without_smart() {
        let supported = |vendor| {
            state_for_disk(Some("hdd"), None, vendor, None)
                .unwrap()
                .supported
        };
        assert!(supported(Some("ATA")));
        assert!(!supported(Some("SEAGATE")));
        assert!(!supported(None));
    }

    #[test]
    fn a_saved_timeout_stays_visible_on_a_disk_that_lost_support() {
        assert_eq!(
            state_for_disk(Some("ssd"), Some("sata"), Some("ATA"), Some(30)),
            Some(SpindownState {
                supported: false,
                timeout_minutes: Some(30),
            })
        );
    }

    #[test]
    fn restore_skips_only_disks_known_to_be_unsupported() {
        assert!(restorable(Some("hdd"), Some("sata")));
        // SMART not polled yet, or a USB bridge: keep restoring.
        assert!(restorable(Some("hdd"), None));
        assert!(!restorable(Some("ssd"), Some("sata")));
        assert!(!restorable(Some("hdd"), Some("sas")));
        assert!(!restorable(None, None));
    }

    #[test]
    fn detects_a_rejected_command_despite_a_successful_exit() {
        assert!(command_rejected(
            "SG_IO: bad/missing sense data, sb[]:  70 00 05 00 00 00 00 0a 00 00 00 00 20 00\n"
        ));
        assert!(command_rejected(
            "SG_IO: bad/missing sense data, sb[]:  72 05 20 00 00 00 00 00\n"
        ));
        // Recovered error: the command ran, the controller just gave no status.
        assert!(!command_rejected(
            "SG_IO: bad/missing sense data, sb[]:  70 00 01 00 00 00 00 0a 00 00 00 00 00 1d\n"
        ));
        assert!(!command_rejected(""));
    }

    #[tokio::test]
    async fn set_rejects_unoffered_timeouts_before_touching_a_disk() {
        let error = set(
            SpindownUpdate {
                path: "/dev/null".into(),
                timeout_minutes: Some(7),
            },
            &[],
        )
        .await
        .unwrap_err();
        assert!(error.contains("7 minutes"), "{error}");
    }
}
