//! Local storage policies, portable definitions and durable operation records.

pub mod engine;
pub mod protocol;
pub mod storage;

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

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

/// Locate the local Dropbox directory without contacting Dropbox.
pub fn discover_dropbox() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let cloud = home.join("Library/CloudStorage");
    [cloud.join("Dropbox"), home.join("Dropbox")]
        .into_iter()
        .chain(
            std::fs::read_dir(cloud)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| {
                    entry
                        .file_name()
                        .to_str()?
                        .starts_with("Dropbox-")
                        .then(|| entry.path())
                }),
        )
        .find_map(|path| path.canonicalize().ok().filter(|path| path.is_dir()))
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
