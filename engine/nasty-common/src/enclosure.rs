//! SCSI Enclosure Services (SES) slot topology (#374).
//!
//! The kernel's `ses` driver publishes every SES-capable enclosure (a SAS
//! JBOD backplane, an enterprise HBA's backplane) under
//! `/sys/class/enclosure/<H:C:T:L>/`. Each element of the enclosure is a
//! component directory:
//!
//! ```text
//! /sys/class/enclosure/0:0:8:0/
//! ├── components            total element count
//! ├── Slot01/               name comes from the enclosure's descriptor
//! │   ├── device -> …/0:0:1:0     present only while a drive sits in the bay
//! │   ├── slot                    physical slot number (when the enclosure reports one)
//! │   ├── locate                  write 1 / 0 to start / stop the locate LED
//! │   ├── fault, status, type, active, power_status
//! └── …
//! ```
//!
//! The component directory name is whatever text the enclosure's
//! descriptor carries (`Slot01`, `Disk 1`, `ArrayDevice00`…), or a plain
//! index when it carries none — it is not a fixed `slot-N` pattern. The
//! physical slot number lives in the component's `slot` attribute, and
//! `device` points at the SCSI device, whose `block/` directory names the
//! block device. Everything here is plain sysfs: no SES userspace tools.

use std::collections::HashMap;
use std::path::Path;

/// Where the kernel publishes enclosures.
pub const SYSFS_ENCLOSURE_ROOT: &str = "/sys/class/enclosure";

/// How long `system.disk.locate` keeps a locate LED lit before the engine
/// turns it off again, so an LED nobody remembers to stop does not blink
/// for days.
pub const LOCATE_SECONDS: u64 = 30;

/// Parameters of `system.disk.locate`: the bay as `DiskHealth` reports it.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
pub struct LocateRequest {
    /// `DiskHealth.enclosure_id`, e.g. `0:0:8:0`.
    pub enclosure_id: String,
    /// `DiskHealth.enclosure_component`, e.g. `Slot05`.
    pub component: String,
    /// `true` lights the locate LED for 30 seconds; `false` turns it off now.
    pub enabled: bool,
}

/// The enclosure bay a block device sits in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnclosureSlot {
    /// Enclosure directory name under `/sys/class/enclosure`, the SES
    /// device's SCSI address (e.g. `0:0:8:0`).
    pub enclosure_id: String,
    /// Component directory name inside the enclosure (e.g. `Slot01`).
    /// Together with `enclosure_id` this addresses the bay's `locate` file.
    pub component: String,
    /// Physical slot number from the component's `slot` attribute, when
    /// the enclosure reports one.
    pub slot: Option<u32>,
}

/// Map every block device that sits in an SES enclosure bay to that bay,
/// keyed by block device name (`sdab`, not `/dev/sdab`).
///
/// Enclosures and components are visited in name order and the first
/// mapping for a device wins, so a dual-pathed drive that two enclosure
/// views both report resolves the same way every poll. A host without
/// enclosures (direct-attach SATA, NVMe, VMs) yields an empty map.
pub fn enclosure_slots(root: &Path) -> HashMap<String, EnclosureSlot> {
    let mut out = HashMap::new();
    for enclosure_id in sorted_names(root) {
        let enclosure = root.join(&enclosure_id);
        for component in sorted_names(&enclosure) {
            let dir = enclosure.join(&component);
            if !is_component_dir(&dir) {
                continue;
            }
            // An empty bay has no `device` link.
            let Ok(scsi_device) = std::fs::canonicalize(dir.join("device")) else {
                continue;
            };
            let slot = std::fs::read_to_string(dir.join("slot"))
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok());
            for block in sorted_names(&scsi_device.join("block")) {
                out.entry(block).or_insert_with(|| EnclosureSlot {
                    enclosure_id: enclosure_id.clone(),
                    component: component.clone(),
                    slot,
                });
            }
        }
    }
    out
}

/// Turn a bay's locate LED on or off by writing its `locate` attribute.
///
/// Both names must be single path components that exist under `root`, and
/// the component must be a real enclosure component directory, so the
/// caller cannot steer the write anywhere else in sysfs.
pub fn set_locate(
    root: &Path,
    enclosure_id: &str,
    component: &str,
    on: bool,
) -> Result<(), String> {
    for (what, name) in [("enclosure_id", enclosure_id), ("component", component)] {
        if !is_plain_name(name) {
            return Err(format!("invalid {what} {name:?}"));
        }
    }
    let enclosure = root.join(enclosure_id);
    if !enclosure.exists() {
        return Err(format!("no enclosure {enclosure_id:?}"));
    }
    let dir = enclosure.join(component);
    if !is_component_dir(&dir) {
        return Err(format!(
            "enclosure {enclosure_id:?} has no component {component:?}"
        ));
    }
    let path = dir.join("locate");
    std::fs::write(&path, if on { "1" } else { "0" })
        .map_err(|e| format!("write {}: {e}", path.display()))
}

/// A component is a real (non-symlink) directory with a `locate`
/// attribute. This skips the enclosure's own `device`, `subsystem` and
/// `power` entries.
fn is_component_dir(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) && dir.join("locate").exists()
}

fn is_plain_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\0')
}

fn sorted_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    /// Hand-built `/sys` shape: SCSI devices under `devices/`, the
    /// enclosure class directory under `class/enclosure/` linking to them.
    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        devices: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("class/enclosure");
            let devices = tmp.path().join("devices");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::create_dir_all(&devices).unwrap();
            Self {
                _tmp: tmp,
                root,
                devices,
            }
        }

        /// An enclosure with its own `device` link and a `power` dir, as
        /// the kernel lays it out.
        fn enclosure(&self, id: &str) -> PathBuf {
            let ses = self.devices.join(id);
            std::fs::create_dir_all(&ses).unwrap();
            let enc = self.root.join(id);
            std::fs::create_dir_all(enc.join("power")).unwrap();
            std::fs::write(enc.join("components"), "24\n").unwrap();
            symlink(&ses, enc.join("device")).unwrap();
            enc
        }

        /// A bay; `drive` is `(scsi address, block names)` for an occupied one.
        fn component(
            &self,
            enc: &Path,
            name: &str,
            slot: Option<&str>,
            drive: Option<(&str, &[&str])>,
        ) {
            let dir = enc.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("locate"), "0\n").unwrap();
            if let Some(slot) = slot {
                std::fs::write(dir.join("slot"), slot).unwrap();
            }
            if let Some((addr, blocks)) = drive {
                let dev = self.devices.join(addr);
                for b in blocks {
                    std::fs::create_dir_all(dev.join("block").join(b)).unwrap();
                }
                symlink(&dev, dir.join("device")).unwrap();
            }
        }
    }

    #[test]
    fn maps_occupied_bays_and_skips_empty_ones() {
        let f = Fixture::new();
        let enc = f.enclosure("0:0:8:0");
        f.component(&enc, "Slot01", Some("1\n"), Some(("0:0:1:0", &["sdb"])));
        f.component(&enc, "Slot02", Some("2\n"), None);
        f.component(&enc, "Disk 5", Some("5"), Some(("0:0:5:0", &["sdab"])));

        let map = enclosure_slots(&f.root);
        assert_eq!(map.len(), 2);
        assert_eq!(
            map["sdb"],
            EnclosureSlot {
                enclosure_id: "0:0:8:0".into(),
                component: "Slot01".into(),
                slot: Some(1),
            }
        );
        assert_eq!(map["sdab"].component, "Disk 5");
        assert_eq!(map["sdab"].slot, Some(5));
    }

    #[test]
    fn missing_or_garbled_slot_attribute_is_none() {
        let f = Fixture::new();
        let enc = f.enclosure("1:0:0:0");
        f.component(&enc, "0", None, Some(("1:0:1:0", &["sdc"])));
        f.component(&enc, "1", Some("n/a"), Some(("1:0:2:0", &["sdd"])));

        let map = enclosure_slots(&f.root);
        assert_eq!(map["sdc"].slot, None);
        assert_eq!(map["sdd"].slot, None);
    }

    #[test]
    fn dual_pathed_drive_resolves_to_first_enclosure() {
        let f = Fixture::new();
        let a = f.enclosure("0:0:8:0");
        let b = f.enclosure("1:0:8:0");
        f.component(&a, "Slot03", Some("3"), Some(("0:0:3:0", &["sde"])));
        f.component(&b, "Slot03", Some("3"), Some(("1:0:3:0", &["sde"])));

        assert_eq!(enclosure_slots(&f.root)["sde"].enclosure_id, "0:0:8:0");
    }

    #[test]
    fn no_enclosures_is_empty() {
        let f = Fixture::new();
        assert!(enclosure_slots(&f.root).is_empty());
        assert!(enclosure_slots(&f.root.join("absent")).is_empty());
    }

    #[test]
    fn set_locate_writes_the_bay_attribute() {
        let f = Fixture::new();
        let enc = f.enclosure("0:0:8:0");
        f.component(&enc, "Disk 1", Some("1"), None);

        set_locate(&f.root, "0:0:8:0", "Disk 1", true).unwrap();
        assert_eq!(
            std::fs::read_to_string(enc.join("Disk 1/locate")).unwrap(),
            "1"
        );
        set_locate(&f.root, "0:0:8:0", "Disk 1", false).unwrap();
        assert_eq!(
            std::fs::read_to_string(enc.join("Disk 1/locate")).unwrap(),
            "0"
        );
    }

    #[test]
    fn set_locate_refuses_paths_outside_a_component() {
        let f = Fixture::new();
        let enc = f.enclosure("0:0:8:0");
        f.component(&enc, "Slot01", Some("1"), None);

        for (enc_id, comp) in [
            ("..", "Slot01"),
            ("0:0:8:0", ".."),
            ("0:0:8:0", "../0:0:8:0/Slot01"),
            ("0:0:8:0", ""),
            ("0:0:8:0", "device"), // the enclosure's own SCSI device link
            ("0:0:8:0", "power"),  // a directory, but not a component
            ("0:0:8:0", "Slot99"),
            ("9:9:9:9", "Slot01"),
        ] {
            assert!(
                set_locate(&f.root, enc_id, comp, true).is_err(),
                "{enc_id:?}/{comp:?} should be refused"
            );
        }
        assert_eq!(
            std::fs::read_to_string(enc.join("Slot01/locate")).unwrap(),
            "0\n"
        );
    }
}
