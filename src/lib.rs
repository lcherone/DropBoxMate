//! Local storage policies, portable definitions and durable operation records.

pub mod engine;
pub mod protocol;
pub mod storage;

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

/// Storage policy attached to one managed item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Backup,
    Sync,
    Linked,
    Archive,
    Reference,
}

/// Policy for files removed from a backup source.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Deletion {
    #[default]
    Preserve,
    Recover,
    Retain,
    Mirror,
}

/// Defines when a managed item should run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Schedule {
    #[default]
    Manual,
    Continuous,
    Startup,
    Interval {
        seconds: u64,
        catch_up: bool,
    },
}

/// Device-local controls for background storage work.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub concurrent_jobs: usize,
    pub transfer_mib_per_second: u64,
    pub minimum_free_mib: u64,
    pub pause_on_battery: bool,
    pub notifications: bool,
    pub appearance: String,
    pub default_deletion: Deletion,
    pub default_retention_days: u64,
    pub default_exclusions: Vec<String>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            concurrent_jobs: 2,
            transfer_mib_per_second: 0,
            minimum_free_mib: 0,
            pause_on_battery: false,
            notifications: true,
            appearance: "system".into(),
            default_deletion: Deletion::Preserve,
            default_retention_days: 30,
            default_exclusions: Vec::new(),
        }
    }
}

/// A portable definition of one file or directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub name: String,
    pub source: Option<PathBuf>,
    pub destination: PathBuf,
    pub mode: Mode,
    #[serde(default)]
    pub provider: storage::Provider,
    #[serde(default)]
    pub exclusions: Vec<String>,
    #[serde(default)]
    pub deletion: Deletion,
    #[serde(default)]
    pub retention_seconds: Option<u64>,
    #[serde(default = "notifications_enabled")]
    pub notifications: bool,
    #[serde(default)]
    pub schedule: Schedule,
}

/// A local operation requested for a managed item.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    Reconcile,
    Preflight,
    UpdatePolicy {
        item: Box<Item>,
    },
    ExcludePath {
        scan: i64,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
    },
    CompressedBackup,
    Incremental {
        paths: Vec<PathBuf>,
    },
    Verify,
    Restore {
        target: PathBuf,
    },
    CommitArchive {
        cloud_confirmed: bool,
    },
    Unlink,
    ReleaseLinkedOriginal,
    Unmanage {
        remove_link: bool,
        restore_original: bool,
    },
    Transition {
        mode: Mode,
    },
    ConvertReference {
        mode: Mode,
        target: PathBuf,
        destination: PathBuf,
    },
    RemapReference {
        destination: PathBuf,
    },
    Resolve {
        path: PathBuf,
        choice: Resolution,
    },
}

/// Policy for resolving a recorded conflict.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    Local,
    Dropbox,
    Both,
    Manual,
}

/// Locate an unambiguous Dropbox folder without contacting Dropbox.
pub fn discover_dropbox() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    discover_dropbox_from(&home)
}

/// The path recorded for one account in Dropbox's local metadata.
#[derive(Deserialize)]
struct DropboxLocation {
    path: PathBuf,
}

/// Prefer Dropbox's own registration, then check for a single conventional location.
fn discover_dropbox_from(home: &Path) -> Option<PathBuf> {
    let info = home.join(".dropbox/info.json");
    match fs::metadata(&info) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= 64 * 1024 => {
            let accounts: BTreeMap<String, DropboxLocation> =
                serde_json::from_slice(&fs::read(info).ok()?).ok()?;
            if accounts.len() != 1 {
                return None;
            }
            let location = &accounts.values().next()?.path;
            if !location.is_absolute() {
                return None;
            }
            return storage::Provider::Dropbox.validate_root(location).ok();
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        _ => return None,
    }

    let cloud = home.join("Library/CloudStorage");
    let entries = match fs::read_dir(cloud) {
        Ok(entries) => Some(entries),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return None,
    };
    let mut locations = BTreeSet::new();
    for entry in entries.into_iter().flatten() {
        let entry = entry.ok()?;
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| name == "Dropbox" || name.starts_with("Dropbox-"))
            && let Ok(root) = storage::Provider::Dropbox.validate_root(&entry.path())
        {
            locations.insert(root);
            if locations.len() > 1 {
                return None;
            }
        }
    }
    locations.pop_first().or_else(|| {
        storage::Provider::Dropbox
            .validate_root(&home.join("Dropbox"))
            .ok()
    })
}

/// Resolve an explicit portable path against this machine.
pub fn expand_path(path: &Path, dropbox: &Path) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("$DROPBOX") {
        return dropbox.join(rest);
    }
    if let (Ok(rest), Some(home)) = (path.strip_prefix("$HOME"), std::env::var_os("HOME")) {
        return PathBuf::from(home).join(rest);
    }
    path.to_owned()
}

fn notifications_enabled() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;

    /// Prefer the registered folder and leave account ambiguity for the folder chooser.
    #[test]
    fn discovers_only_an_unambiguous_dropbox() -> Result<()> {
        let home = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let result = (|| -> Result<()> {
            let legacy = home.join("Dropbox");
            let cloud = home.join("Library/CloudStorage");
            let personal = cloud.join("Dropbox-Personal");
            let team = cloud.join("Dropbox-Team");
            let moved = home.join("Moved Dropbox");
            fs::create_dir_all(&legacy)?;
            assert_eq!(discover_dropbox_from(&home), Some(legacy.canonicalize()?));
            fs::create_dir_all(&personal)?;
            assert_eq!(discover_dropbox_from(&home), Some(personal.canonicalize()?));
            fs::create_dir_all(&team)?;
            assert_eq!(discover_dropbox_from(&home), None);
            fs::create_dir_all(&moved)?;
            fs::create_dir_all(home.join(".dropbox"))?;
            let info = home.join(".dropbox/info.json");
            fs::write(
                &info,
                serde_json::to_vec(&serde_json::json!({
                    "personal": {"path": &moved, "host": 123}
                }))?,
            )?;
            assert_eq!(discover_dropbox_from(&home), Some(moved.canonicalize()?));
            fs::write(
                &info,
                serde_json::to_vec(&serde_json::json!({
                    "business": {"path": &team},
                    "personal": {"path": &moved}
                }))?,
            )?;
            assert_eq!(discover_dropbox_from(&home), None);
            fs::write(
                &info,
                serde_json::to_vec(&serde_json::json!({
                    "personal": {"path": home.join("Missing account folder")}
                }))?,
            )?;
            assert_eq!(discover_dropbox_from(&home), None);
            fs::write(&info, b"temporarily incomplete")?;
            assert_eq!(discover_dropbox_from(&home), None);
            fs::write(&info, br#"{"personal":{"path":"relative"}}"#)?;
            assert_eq!(discover_dropbox_from(&home), None);
            Ok(())
        })();
        let cleanup = fs::remove_dir_all(home);
        result?;
        cleanup?;
        Ok(())
    }
}
