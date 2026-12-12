//! Durable storage engine, independent of the desktop process.

mod cleanup;
mod files;

use crate::{
    Action, Deletion, Item, Mode, Preferences, Resolution, Schedule, expand_path, protocol::Request,
};
use anyhow::{Context, Result, ensure};
use globset::{Glob, GlobSet, GlobSetBuilder};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    os::unix::fs::{MetadataExt, symlink},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
struct Environment {
    dropbox: PathBuf,
    namespace: PathBuf,
    #[serde(default)]
    provider: crate::storage::Provider,
    #[serde(default)]
    requires_mount: bool,
}

impl Environment {
    /// Check the chosen Dropbox folder and any mount boundary captured during setup.
    fn available_dropbox_root(&self) -> Result<PathBuf> {
        let root = files::checked(&self.dropbox)?;
        let metadata = fs::symlink_metadata(&root)
            .ok()
            .filter(fs::Metadata::is_dir)
            .context("Dropbox directory is unavailable")?;
        ensure!(
            !self.requires_mount || files::is_mount_boundary(&root, &metadata).unwrap_or(false),
            "Dropbox directory is unavailable"
        );
        Ok(root)
    }
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    schema: u32,
    environment: String,
    revision: String,
    #[serde(default)]
    parents: Vec<String>,
    created: u64,
    minimum_version: String,
    writer: String,
    items: Vec<Item>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Managed {
    item: Item,
    enabled: bool,
    #[serde(default)]
    awaiting_review: bool,
    source_override: Option<PathBuf>,
    last_run: u64,
}

impl Managed {
    /// Keep a device path only while the portable mode and locations match.
    fn mapping_for(&self, item: &Item) -> Option<PathBuf> {
        if self.item.mode == item.mode
            && self.item.source == item.source
            && self.item.destination == item.destination
        {
            self.source_override.clone()
        } else {
            None
        }
    }

    /// Allow timer and filesystem triggers only after explicit first-run approval.
    fn runs_automatically(&self) -> bool {
        self.enabled && !self.awaiting_review
    }

    /// Arm the watch before dispatching any first run.
    fn watches_changes(&self) -> bool {
        self.enabled && matches!(self.item.schedule, Schedule::Continuous)
    }

    /// Distinguish a missing archive source from a present or inaccessible one.
    fn missing_archive_original(&self, source: Option<&Path>) -> bool {
        self.item.mode == Mode::Archive
            && source.is_some_and(|source| {
                matches!(fs::symlink_metadata(source), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            })
    }

    /// Check that Dropbox confirmation applies to the current verified archive.
    fn confirmed_archive(&self, archive: Option<(Option<u64>, Option<u64>)>) -> bool {
        matches!(archive, Some((Some(verified), Some(_))) if verified == self.last_run)
    }

    /// Require an archive policy that includes the entire original.
    fn check_archive_release_exclusions(&self) -> Result<()> {
        ensure!(
            self.item.exclusions.is_empty(),
            "Archive contains exclusions. Remove them and run the archive again before releasing the original."
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Conflict {
    local: Option<String>,
    dropbox: Option<String>,
    preserved: PathBuf,
}

impl Conflict {
    /// Identify a disagreement involving a folder and a file or a missing entry.
    fn is_structural(&self) -> bool {
        self.local.as_deref() == Some("directory") || self.dropbox.as_deref() == Some("directory")
    }

    /// Require manual reconciliation when a choice would replace or remove a folder.
    fn check_resolution(&self, choice: &Resolution) -> Result<()> {
        ensure!(
            !self.is_structural() || matches!(choice, Resolution::Manual),
            "This conflict involves a folder. Make both locations match, then choose Resolved Manually."
        );
        Ok(())
    }
}

/// Identify the exact local entry published by an Unmanage operation.
#[derive(Serialize, Deserialize)]
struct UnmanagePathChange {
    source: PathBuf,
    destination: PathBuf,
    published: PathBuf,
    device: u64,
    inode: u64,
}

impl UnmanagePathChange {
    /// Check the publication without following the final entry if it is a link.
    fn matches_published(&self) -> Result<bool> {
        match fs::symlink_metadata(&self.published) {
            Ok(metadata) => Ok(metadata.dev() == self.device && metadata.ino() == self.inode),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}

type Inventory = BTreeMap<PathBuf, String>;

const DEFAULT_RETENTION_SECONDS: u64 = 30 * 86_400;
const RETENTION_RETRY_SECONDS: u64 = 3_600;

/// A durable job reserved for execution by the worker.
pub struct Work {
    id: i64,
    item: String,
    action: String,
}

/// Source and Dropbox paths to monitor for a continuous item.
pub struct ItemWatchPaths {
    pub source: Option<PathBuf>,
    pub sync_destination: Option<PathBuf>,
}

/// Recently verified file pairs produced by one completed sync.
struct SyncEchoes {
    recorded: Instant,
    files: BTreeMap<PathBuf, (files::Fingerprint, files::Fingerprint)>,
}

const SYNC_ECHO_TTL: Duration = Duration::from_secs(10);
const MAX_SYNC_ECHO_FILES: usize = 16;

/// Owns persistent local state and serializes filesystem changes.
pub struct Engine {
    db: Connection,
    state: PathBuf,
    device: String,
    active: std::cell::Cell<Option<i64>>,
    power: std::cell::Cell<(u64, bool)>,
    sync_echoes: Arc<Mutex<BTreeMap<String, SyncEchoes>>>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Compare paths by exact components.
fn paths_overlap_exact(first: &Path, second: &Path) -> bool {
    first.starts_with(second) || second.starts_with(first)
}

/// Restrict a sorted inventory to the selected relative path and its descendants.
fn subtree<'a, T>(
    inventory: &'a BTreeMap<PathBuf, T>,
    path: &'a Path,
) -> impl Iterator<Item = (&'a PathBuf, &'a T)> {
    use std::ops::Bound::{Included, Unbounded};
    inventory
        .range::<Path, _>((Included(path), Unbounded))
        .take_while(move |(entry, _)| entry.starts_with(path))
}

fn overlaps(first: &Path, second: &Path) -> bool {
    let first = PathBuf::from(first.to_string_lossy().to_lowercase());
    let second = PathBuf::from(second.to_string_lossy().to_lowercase());
    paths_overlap_exact(&first, &second)
}

/// Match reported changes against the registered watch and, when known, its disk spelling.
fn overlaps_watch(path: &Path, registered: &Path, disk: Option<&(PathBuf, bool)>) -> bool {
    paths_overlap_exact(registered, path)
        || match disk {
            Some((actual, true)) => paths_overlap_exact(actual, path),
            Some((actual, false)) => overlaps(actual, path),
            None => overlaps(registered, path),
        }
}

/// Retain broad watch events and skip descendants covered by a configured exclusion.
fn relevant_watch_change(
    path: &Path,
    registered: &Path,
    disk: Option<&(PathBuf, bool)>,
    exclusions: Option<&GlobSet>,
) -> bool {
    if !overlaps_watch(path, registered, disk) {
        return false;
    }
    let Some(exclusions) = exclusions else {
        return true;
    };
    let relative = disk
        .and_then(|(actual, _)| path.strip_prefix(actual).ok())
        .or_else(|| path.strip_prefix(registered).ok());
    !relative.is_some_and(|path| files::excluded_path(path, exclusions))
}

/// Compare storage paths with their volume's spelling where it is known.
fn storage_paths_overlap(first: &Path, second: &Path) -> bool {
    if paths_overlap_exact(first, second) {
        return true;
    }
    match (
        files::path_with_disk_spelling(first),
        files::path_with_disk_spelling(second),
    ) {
        (Some((first, true)), Some((second, true))) => paths_overlap_exact(&first, &second),
        (Some((first, _)), Some((second, _))) => overlaps(&first, &second),
        _ => overlaps(first, second),
    }
}

impl Engine {
    /// Open the operational database and mark interrupted jobs for review.
    pub fn open(state: &Path) -> Result<Self> {
        fs::create_dir_all(state)?;
        let state = state.canonicalize()?;
        let db = Connection::open(state.join("local.sqlite3"))?;
        db.busy_timeout(std::time::Duration::from_secs(3))?;
        db.execute_batch("
            PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS items (id TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS jobs (id INTEGER PRIMARY KEY, item TEXT NOT NULL, action TEXT NOT NULL,
                state TEXT NOT NULL, queued INTEGER NOT NULL, started INTEGER, finished INTEGER, error TEXT,
                attempts INTEGER NOT NULL DEFAULT 0);
            -- Match the claim predicates so SQLite can use the index without indexing terminal jobs.
            CREATE INDEX IF NOT EXISTS jobs_claim_state ON jobs(state,id)
                WHERE state='queued' OR state IN ('running','paused','cancelling');
            CREATE INDEX IF NOT EXISTS jobs_activity_pending ON jobs(id)
                WHERE state IN ('queued','running','paused','cancelling','recovery_required');
            CREATE INDEX IF NOT EXISTS jobs_activity_recency ON jobs(queued DESC,id DESC);
            CREATE INDEX IF NOT EXISTS jobs_item_verification ON jobs(item,id)
                WHERE json_valid(action) AND json_extract(action,'$.kind')='verify';
            CREATE INDEX IF NOT EXISTS jobs_item_reconciliation ON jobs(item,queued)
                WHERE json_valid(action) AND json_extract(action,'$.kind') IN ('reconcile','incremental');
            CREATE TABLE IF NOT EXISTS item_stats (item TEXT PRIMARY KEY, logical_bytes INTEGER, files INTEGER);
            CREATE TABLE IF NOT EXISTS archive_release (item TEXT PRIMARY KEY, inventory TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS archive_state (item TEXT PRIMARY KEY, local_verified INTEGER, cloud_confirmed INTEGER);
            CREATE TABLE IF NOT EXISTS unmanage_path (item TEXT PRIMARY KEY, job INTEGER NOT NULL, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS retained_deletions (
                item TEXT NOT NULL, path TEXT NOT NULL, hash TEXT NOT NULL, observed INTEGER NOT NULL,
                PRIMARY KEY (item,path));
            CREATE INDEX IF NOT EXISTS retained_deletions_due ON retained_deletions (item,observed);
            CREATE TABLE IF NOT EXISTS baseline (item TEXT PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS conflicts (item TEXT, path TEXT, data TEXT, PRIMARY KEY(item,path));
            CREATE TABLE IF NOT EXISTS job_files (job INTEGER, entry INTEGER, path TEXT, bytes INTEGER,
                PRIMARY KEY(job,entry));
            CREATE TABLE IF NOT EXISTS recovery_sources (version TEXT PRIMARY KEY, source TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS job_results (job INTEGER PRIMARY KEY, data TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS transfer_estimates (job INTEGER PRIMARY KEY, bytes INTEGER);
            CREATE TABLE IF NOT EXISTS progress (job INTEGER PRIMARY KEY, total INTEGER NOT NULL,
                files INTEGER NOT NULL, bytes INTEGER NOT NULL, current TEXT);
            UPDATE jobs SET state='recovery_required', error='Service interrupted this operation' WHERE state IN ('running','paused','cancelling');
        ")?;
        let mut engine = Self {
            db,
            state,
            device: String::new(),
            active: std::cell::Cell::new(None),
            power: std::cell::Cell::new((0, false)),
            sync_echoes: Arc::default(),
        };
        engine.device = engine
            .get::<String>("device")?
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        engine.set("device", &engine.device)?;
        Ok(engine)
    }

    /// Open the bounded worker's independent connection without recovering jobs.
    pub fn worker(&self) -> Result<Self> {
        let db = Connection::open(self.state.join("local.sqlite3"))?;
        db.busy_timeout(std::time::Duration::from_secs(3))?;
        Ok(Self {
            db,
            state: self.state.clone(),
            device: self.device.clone(),
            active: std::cell::Cell::new(None),
            power: std::cell::Cell::new((0, false)),
            sync_echoes: Arc::clone(&self.sync_echoes),
        })
    }

    fn get<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let data: Option<String> = self
            .db
            .query_row("SELECT data FROM settings WHERE key=?1", [key], |r| {
                r.get(0)
            })
            .optional()?;
        data.map(|data| serde_json::from_str(&data))
            .transpose()
            .map_err(Into::into)
    }

    fn set(&self, key: &str, value: &impl Serialize) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO settings VALUES (?1,?2)",
            params![key, serde_json::to_string(value)?],
        )?;
        Ok(())
    }

    /// Resolve the permitted number of simultaneous independent jobs.
    pub fn concurrency(&self) -> Result<usize> {
        Ok(self.preferences()?.concurrent_jobs)
    }

    fn preferences(&self) -> Result<Preferences> {
        Ok(self.get("preferences")?.unwrap_or_default())
    }

    fn battery_pause(&self) -> Result<bool> {
        if !self.preferences()?.pause_on_battery {
            return Ok(false);
        }
        let (observed, battery) = self.power.get();
        if now().saturating_sub(observed) < 5 {
            return Ok(battery);
        }
        let battery = std::process::Command::new("/usr/bin/pmset")
            .args(["-g", "batt"])
            .output()
            .is_ok_and(|output| {
                String::from_utf8_lossy(&output.stdout).contains("'Battery Power'")
            });
        self.power.set((now(), battery));
        Ok(battery)
    }

    fn copy(
        &self,
        source: &Path,
        target: &Path,
        digest: &str,
        previous: Option<&str>,
    ) -> Result<()> {
        let preferences = self.preferences()?;
        let size = if digest == "directory" {
            0
        } else {
            fs::metadata(source)?.len()
        };
        if size > 0 && preferences.minimum_free_mib > 0 {
            let reserve = preferences.minimum_free_mib.saturating_mul(1024 * 1024);
            ensure!(
                files::free_bytes(target)? >= reserve.saturating_add(size),
                "Insufficient disk space above the configured reserve"
            );
        }
        let started = Instant::now();
        let mut last_check = started;
        files::copy(
            source,
            target,
            digest,
            previous,
            |bytes| {
                let rate = preferences.transfer_mib_per_second;
                if bytes == size || last_check.elapsed() >= Duration::from_millis(150) {
                    self.checkpoint()?;
                    last_check = Instant::now();
                }
                if rate > 0 {
                    let seconds = bytes as f64 / (rate as f64 * 1048576.0);
                    let budget = Duration::from_secs_f64(seconds);
                    while started.elapsed() < budget {
                        self.checkpoint()?;
                        std::thread::sleep(
                            budget
                                .saturating_sub(started.elapsed())
                                .min(Duration::from_millis(200)),
                        );
                    }
                }
                Ok(())
            },
            self.periodic_checkpoint(),
        )
    }

    fn environment(&self) -> Result<Environment> {
        self.get("environment")?
            .context("Choose a Dropbox directory first")
    }

    fn root(&self) -> Result<PathBuf> {
        let env = self.environment()?;
        files::checked(&env.available_dropbox_root()?.join(env.namespace))
    }

    fn items(&self) -> Result<Vec<Managed>> {
        self.db
            .prepare("SELECT data FROM items ORDER BY id")?
            .query_map([], |row| row.get::<_, String>(0))?
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect()
    }

    /// Read the latest local verification and Dropbox confirmation for an item.
    fn archive_status(&self, id: &str) -> Result<Option<(Option<u64>, Option<u64>)>> {
        Ok(self
            .db
            .query_row(
                "SELECT local_verified,cloud_confirmed FROM archive_state WHERE item=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// Return stored inventory and current availability without walking watched trees.
    fn listing(&self) -> Result<Value> {
        let mut query = self.db.prepare(
            "SELECT items.data, item_stats.logical_bytes, item_stats.files,
                    archive_state.local_verified, archive_state.cloud_confirmed,
                    (SELECT state FROM jobs WHERE item=items.id AND json_valid(action)
                        AND json_extract(action,'$.kind')='verify' ORDER BY id DESC LIMIT 1),
                    (SELECT COUNT(*) FROM conflicts WHERE item=items.id),
                    unmanage_path.job
             FROM items LEFT JOIN item_stats ON item_stats.item=items.id
             LEFT JOIN archive_state ON archive_state.item=items.id
             LEFT JOIN unmanage_path ON unmanage_path.item=items.id ORDER BY items.id",
        )?;
        let mut rows = query.query([])?;
        let mut values = Vec::new();
        while let Some(row) = rows.next()? {
            let raw: String = row.get(0)?;
            let managed: Managed = serde_json::from_str(&raw)?;
            let logical_bytes: Option<u64> = row.get(1)?;
            let files: Option<u64> = row.get(2)?;
            let (local_verified, cloud_confirmed): (Option<u64>, Option<u64>) =
                if managed.item.mode == Mode::Archive {
                    (row.get(3)?, row.get(4)?)
                } else {
                    (None, None)
                };
            let verification: Option<String> = row.get(5)?;
            let conflicts: u64 = row.get(6)?;
            let pending_unmanage_job: Option<i64> = row.get(7)?;
            let paths = self.paths(&managed).ok();
            let local = paths.as_ref().and_then(|(source, _)| source.as_deref());
            let released = managed.confirmed_archive(Some((local_verified, cloud_confirmed)))
                && managed.missing_archive_original(local);
            let overdue = match managed.item.schedule {
                Schedule::Interval { seconds, .. }
                    if managed.enabled && managed.last_run > 0 && !released =>
                {
                    now().saturating_sub(managed.last_run) > seconds.saturating_mul(2)
                }
                _ => false,
            };
            let mut value = json!(managed);
            value["status"] = json!({
                "logical_bytes":logical_bytes, "files":files,
                "local_present":local.map(Path::exists),
                "dropbox_present":paths.as_ref().is_some_and(|value| value.1.exists()),
                "dropbox_path":paths.as_ref().map(|value| &value.1),
                "local_path":local,
                "local_verified":local_verified,
                "cloud_confirmed":cloud_confirmed,
                "archive_released":released,
                "verification":verification, "conflicts":conflicts, "backup_overdue":overdue,
                "pending_unmanage_job":pending_unmanage_job,
            });
            values.push(value);
        }
        Ok(json!(values))
    }

    fn item(&self, id: &str) -> Result<Managed> {
        let raw: String = self
            .db
            .query_row("SELECT data FROM items WHERE id=?1", [id], |row| row.get(0))?;
        Ok(serde_json::from_str(&raw)?)
    }

    fn save(&self, managed: &Managed) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO items VALUES (?1,?2)",
            params![managed.item.id, serde_json::to_string(managed)?],
        )?;
        Ok(())
    }

    /// Record successful reconciliation and its current local archive verification together.
    fn save_reconciliation(&self, managed: &mut Managed) -> Result<()> {
        managed.last_run = now();
        if managed.item.mode != Mode::Archive {
            return self.save(managed);
        }
        let transaction = self.db.unchecked_transaction()?;
        transaction.execute(
            "INSERT OR REPLACE INTO archive_state VALUES (?1,?2,NULL)",
            params![managed.item.id, managed.last_run],
        )?;
        self.save(managed)?;
        transaction.commit()?;
        Ok(())
    }

    fn paths(&self, managed: &Managed) -> Result<(Option<PathBuf>, PathBuf)> {
        let env = self.environment()?;
        files::relative(&managed.item.destination)?;
        let root = self.root()?;
        let destination = if managed.item.mode == Mode::Reference {
            env.dropbox.join(&managed.item.destination)
        } else {
            let bucket = if managed.item.mode == Mode::Archive {
                "Archives"
            } else {
                "Managed"
            };
            root.join(bucket).join(&managed.item.destination)
        };
        let source = managed
            .source_override
            .as_ref()
            .or(managed.item.source.as_ref())
            .map(|source| files::system_alias(&expand_path(source, &env.dropbox)));
        if let Some(source) = &source {
            // The configured Dropbox and local state roots are stored with resolved spelling.
            let (actual, complete) = files::path_with_disk_spelling(source)
                .unwrap_or_else(|| (source.clone(), false));
            let overlaps_root = |root: &Path| {
                paths_overlap_exact(source, root)
                    || if complete {
                        paths_overlap_exact(&actual, root)
                    } else {
                        overlaps(&actual, root)
                    }
            };
            ensure!(
                source.is_absolute()
                    && source.parent().is_some()
                    && !overlaps_root(&env.dropbox)
                    && !overlaps_root(&self.state),
                "Local source overlaps Dropbox or operational state"
            );
        }
        Ok((source, files::checked(&destination)?))
    }

    fn exclusions(item: &Item) -> Result<GlobSet> {
        let mut builder = GlobSetBuilder::new();
        for rule in &item.exclusions {
            builder.add(Glob::new(rule)?);
        }
        Ok(builder.build()?)
    }

    fn validate(&self, candidate: &Managed) -> Result<()> {
        let (source, destination) = self.paths(candidate)?;
        let managed_link = (candidate.item.mode == Mode::Linked).then_some(destination.as_path());
        self.validate_paths(candidate, source.as_deref(), &destination, managed_link)
    }

    /// Validate a policy while allowing its expected managed link at the local path.
    fn validate_paths(
        &self,
        candidate: &Managed,
        source: Option<&Path>,
        destination: &Path,
        managed_link: Option<&Path>,
    ) -> Result<()> {
        Uuid::parse_str(&candidate.item.id)?;
        ensure!(!candidate.item.name.trim().is_empty(), "Enter an item name");
        if candidate.item.mode != Mode::Reference && candidate.enabled {
            let source = source.context("Choose a local source")?;
            if managed_link
                .is_none_or(|expected| fs::read_link(source).ok().as_deref() != Some(expected))
            {
                files::checked(source)?;
            }
        }
        if candidate.item.mode == Mode::Reference {
            ensure!(
                !storage_paths_overlap(destination, &self.root()?.join(".dropboxmate")),
                "Configuration is reserved"
            );
        }
        Self::exclusions(&candidate.item)?;
        ensure!(
            !matches!(
                candidate.item.schedule,
                Schedule::Interval { seconds: 0, .. }
            ),
            "Interval must be positive"
        );
        for other in self
            .items()?
            .into_iter()
            .filter(|other| other.item.id != candidate.item.id)
        {
            let (other_source, other_dest) = self.paths(&other)?;
            ensure!(
                !storage_paths_overlap(destination, &other_dest)
                    && !source
                        .zip(other_source.as_deref())
                        .is_some_and(|(left, right)| storage_paths_overlap(left, right)),
                "Overlaps managed item {}",
                other.item.name
            );
        }
        Ok(())
    }

    /// Validate a proposed storage mode before restoring or replacing the original path.
    fn review_transition(
        &self,
        managed: &Managed,
        mode: Mode,
        current_destination: &Path,
    ) -> Result<(Managed, PathBuf)> {
        let previous = managed.item.mode;
        ensure!(
            previous != mode && mode != Mode::Reference && previous != Mode::Reference,
            "Use a local restore and register it to convert an existing Dropbox reference"
        );
        let mut item = managed.item.clone();
        item.mode = mode;
        let proposal = Managed {
            item,
            enabled: managed.enabled,
            awaiting_review: managed.awaiting_review,
            source_override: managed.source_override.clone(),
            last_run: managed.last_run,
        };
        let (source, target) = self.paths(&proposal)?;
        let managed_link = if previous == Mode::Linked {
            Some(current_destination)
        } else {
            (mode == Mode::Linked).then_some(target.as_path())
        };
        self.validate_paths(&proposal, source.as_deref(), &target, managed_link)?;
        if target != current_destination
            && let Some(source) = source.as_deref()
            && !(mode == Mode::Linked
                && fs::read_link(source).ok().as_deref() == Some(target.as_path()))
        {
            let copy_source =
                if previous == Mode::Linked || managed.missing_archive_original(Some(source)) {
                    current_destination
                } else {
                    source
                };
            Self::check_transition_target(copy_source, &target)?;
        }
        Ok((proposal, target))
    }

    /// Detect a file and folder collision before preparing the original for transition.
    fn check_transition_target(source: &Path, target: &Path) -> Result<()> {
        let target_metadata = match fs::symlink_metadata(target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let source_metadata = fs::symlink_metadata(source)?;
        ensure!(
            source_metadata.is_dir() == target_metadata.is_dir(),
            "The new Dropbox location at {} contains a {} where the source contains a {}. Move that Dropbox copy to a safe location in Finder before retrying.",
            target.display(),
            if target_metadata.is_dir() {
                "folder"
            } else {
                "file"
            },
            if source_metadata.is_dir() {
                "folder"
            } else {
                "file"
            }
        );
        Ok(())
    }

    fn manifest_path(&self) -> Result<PathBuf> {
        Ok(self.root()?.join(".dropboxmate/manifest.json"))
    }

    fn read_manifest(&self) -> Result<Option<Manifest>> {
        let path = self.manifest_path()?;
        files::checked(&path)?;
        match fs::read(path) {
            Ok(bytes) => {
                let manifest: Manifest = serde_json::from_slice(&bytes)?;
                ensure!(
                    manifest.schema == 1,
                    "Unsupported portable configuration schema"
                );
                Ok(Some(manifest))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Find independently published heads without opening their snapshot contents.
    fn divergent_revisions(&self, head: &Manifest) -> Result<Vec<String>> {
        let directory = self.root()?.join(".dropboxmate/history");
        files::checked(&directory)?;
        let mut graph = BTreeMap::new();
        match fs::read_dir(directory) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    let name = entry.file_name();
                    let Some(edge) = name
                        .to_str()
                        .and_then(|name| name.strip_suffix(".revision"))
                    else {
                        continue;
                    };
                    let (revision, parents) = edge.split_once('_').unwrap_or((edge, ""));
                    if Uuid::parse_str(revision).is_err() {
                        continue;
                    }
                    graph.insert(
                        revision.to_string(),
                        parents
                            .split('+')
                            .filter(|id| Uuid::parse_str(id).is_ok())
                            .map(str::to_owned)
                            .collect::<Vec<_>>(),
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        }
        let mut reachable = BTreeSet::new();
        let mut pending = vec![head.revision.clone()];
        while let Some(revision) = pending.pop() {
            if reachable.insert(revision.clone()) {
                if let Some(parents) = graph.get(&revision) {
                    pending.extend(parents.iter().cloned());
                }
            }
        }
        let referenced = graph.values().flatten().collect::<BTreeSet<_>>();
        Ok(graph
            .keys()
            .filter(|revision| !reachable.contains(*revision) && !referenced.contains(*revision))
            .cloned()
            .collect())
    }

    /// Publish the head and retain a uniquely named revision for concurrent edit recovery.
    fn publish_manifest(&self, manifest: &Manifest) -> Result<()> {
        let directory = self.root()?.join(".dropboxmate/history");
        files::json(
            &directory.join(format!("{}.json", manifest.revision)),
            manifest,
        )?;
        files::json(&self.manifest_path()?, manifest)?;
        let edge = format!(
            "{}_{}.revision",
            manifest.revision,
            manifest.parents.join("+")
        );
        files::json(&directory.join(edge), &())?;
        Ok(())
    }

    /// Confirm that the shared revision still matches this device's imported revision.
    fn ensure_current_revision(&self) -> Result<()> {
        let revision = self.get::<String>("revision")?;
        let head = self.read_manifest()?;
        ensure!(
            head.as_ref().map(|manifest| &manifest.revision) == revision.as_ref(),
            "Dropbox configuration changed. Review the current revision to continue."
        );
        if let Some(head) = head {
            ensure!(
                self.divergent_revisions(&head)?.is_empty(),
                "Dropbox configuration changed. Resolve independently published revisions before continuing."
            );
        }
        Ok(())
    }

    fn export(&self) -> Result<Value> {
        let previous = self.read_manifest()?;
        let revision = self.get::<String>("revision")?;
        ensure!(
            previous.as_ref().map(|value| &value.revision) == revision.as_ref(),
            "Dropbox configuration changed. Review and import its current revision before exporting."
        );
        if let Some(current) = &previous {
            ensure!(
                self.divergent_revisions(current)?.is_empty(),
                "Dropbox configuration changed. Resolve independently published revisions before exporting."
            );
        }
        let manifest = self.snapshot(previous.as_ref())?;
        self.write_device()?;
        self.publish_manifest(&manifest)?;
        self.set("revision", &manifest.revision)?;
        Ok(json!(manifest))
    }

    /// Create a portable revision without changing local operational state.
    fn snapshot(&self, previous: Option<&Manifest>) -> Result<Manifest> {
        Ok(Manifest {
            schema: 1,
            environment: previous
                .map(|value| value.environment.clone())
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
            revision: Uuid::new_v4().to_string(),
            parents: previous
                .map(|manifest| vec![manifest.revision.clone()])
                .unwrap_or_default(),
            created: previous.map(|value| value.created).unwrap_or_else(now),
            minimum_version: env!("CARGO_PKG_VERSION").to_string(),
            writer: self.device.clone(),
            items: self.items()?.into_iter().map(|row| row.item).collect(),
        })
    }

    /// Load and validate a portable manifest before presenting any recovery actions.
    fn portable(&self, file: Option<&Path>) -> Result<Manifest> {
        let manifest = match file {
            Some(path) => {
                let path = files::checked(path)?;
                let input = fs::File::open(path)?;
                ensure!(
                    input.metadata()?.len() <= 32 * 1024 * 1024,
                    "Configuration file is too large"
                );
                serde_json::from_reader(input)?
            }
            None => self
                .read_manifest()?
                .context("No existing Dropbox configuration")?,
        };
        ensure!(
            manifest.schema == 1,
            "Unsupported portable configuration schema"
        );
        let version = |value: &str| {
            value
                .split('.')
                .map(str::parse::<u32>)
                .collect::<std::result::Result<Vec<_>, _>>()
        };
        ensure!(
            version(&manifest.minimum_version)? <= version(env!("CARGO_PKG_VERSION"))?,
            "This configuration requires DropBoxMate {}",
            manifest.minimum_version
        );
        Uuid::parse_str(&manifest.environment)?;
        Uuid::parse_str(&manifest.revision)?;
        let mut seen = BTreeSet::new();
        for item in &manifest.items {
            Uuid::parse_str(&item.id)?;
            ensure!(
                seen.insert(&item.id),
                "Configuration contains duplicate item identifiers"
            );
            files::relative(&item.destination)?;
            Self::exclusions(item)?;
        }
        Ok(manifest)
    }

    /// Reconcile an explicitly reviewed revision and suspend every changed definition.
    fn recover_configuration(
        &mut self,
        file: Option<&Path>,
        revision: &str,
        keep_local: bool,
    ) -> Result<Value> {
        let manifest = self.portable(file)?;
        ensure!(
            manifest.revision == revision,
            "Configuration changed during review. Reopen recovery to continue."
        );
        let current = self.read_manifest()?;
        if keep_local {
            ensure!(
                file.is_none(),
                "Choose the Dropbox revision to publish local definitions"
            );
            let mut replacement = self.snapshot(Some(&manifest))?;
            replacement
                .parents
                .extend(self.divergent_revisions(&manifest)?);
            ensure!(
                self.read_manifest()?
                    .is_some_and(|remote| remote.revision == revision),
                "Dropbox configuration changed during review"
            );
            self.publish_manifest(&replacement)?;
            self.set("revision", &replacement.revision)?;
            self.write_device()?;
            return Ok(json!(self.items()?));
        }
        if file.is_some() {
            ensure!(
                current.is_none() && self.items()?.is_empty(),
                "Recover a standalone file into an empty environment to preserve the existing Dropbox configuration"
            );
        }
        let divergent = if file.is_none() {
            self.divergent_revisions(&manifest)?
        } else {
            Vec::new()
        };
        let previous_environment = if file.is_none() {
            // Dropbox can deliver the head before the previous history entry.
            match self.get::<String>("revision")? {
                Some(revision) if revision == manifest.revision => {
                    Some(manifest.environment.clone())
                }
                Some(revision) => self
                    .history_revision(&revision)
                    .ok()
                    .map(|previous| previous.environment),
                None => None,
            }
        } else {
            None
        };
        self.apply_configuration(&manifest, previous_environment.as_deref(), file.is_none())?;
        if file.is_some() {
            self.export()?;
        } else if !divergent.is_empty() {
            let mut replacement = self.snapshot(Some(&manifest))?;
            replacement.parents.extend(divergent);
            self.publish_manifest(&replacement)?;
            self.set("revision", &replacement.revision)?;
            self.write_device()?;
        } else {
            self.write_device()?;
        }
        Ok(json!(self.items()?))
    }

    /// Apply a portable definition set while preserving unchanged device settings.
    fn apply_configuration(
        &mut self,
        manifest: &Manifest,
        previous_environment: Option<&str>,
        remember_revision: bool,
    ) -> Result<()> {
        let same_environment = previous_environment == Some(manifest.environment.as_str());
        let existing = self
            .items()?
            .into_iter()
            .map(|row| (row.item.id.clone(), row))
            .collect::<BTreeMap<_, _>>();
        if !same_environment {
            let mut pending = self.db.prepare("SELECT item FROM unmanage_path")?;
            for id in pending.query_map([], |row| row.get::<_, String>(0))? {
                let id = id?;
                let reused = existing.get(&id).is_some_and(|row| {
                    manifest
                        .items
                        .iter()
                        .any(|item| item.id == id && json!(item) == json!(row.item))
                });
                ensure!(
                    !reused,
                    "Restore access to the Dropbox configuration used by the pending Unmanage operation, \
                     then retry Unmanage in Activity before importing this revision."
                );
            }
        }
        let incoming = manifest
            .items
            .iter()
            .map(|item| &item.id)
            .collect::<BTreeSet<_>>();
        let tx = self.db.transaction()?;
        for (id, row) in &existing {
            if !incoming.contains(id) {
                tx.execute("DELETE FROM items WHERE id=?1", [id])?;
            }
            let unchanged = same_environment
                && manifest
                    .items
                    .iter()
                    .find(|item| item.id == *id)
                    .is_some_and(|item| json!(item) == json!(row.item));
            if !unchanged {
                tx.execute("UPDATE jobs SET state='cancelled' WHERE item=?1 AND state IN ('queued','recovery_required')", [id])?;
                tx.execute("DELETE FROM baseline WHERE item=?1", [id])?;
                tx.execute("DELETE FROM conflicts WHERE item=?1", [id])?;
                tx.execute("DELETE FROM retained_deletions WHERE item=?1", [id])?;
                tx.execute("DELETE FROM item_stats WHERE item=?1", [id])?;
                tx.execute("DELETE FROM archive_state WHERE item=?1", [id])?;
                tx.execute("DELETE FROM archive_release WHERE item=?1", [id])?;
                tx.execute("DELETE FROM unmanage_path WHERE item=?1", [id])?;
            }
        }
        for item in &manifest.items {
            let previous = existing.get(&item.id);
            if same_environment && previous.is_some_and(|row| json!(row.item) == json!(item)) {
                continue;
            }
            let row = Managed {
                item: item.clone(),
                enabled: false,
                awaiting_review: previous.is_some_and(|row| row.awaiting_review),
                source_override: previous
                    .filter(|_| same_environment)
                    .and_then(|row| row.mapping_for(item)),
                last_run: 0,
            };
            tx.execute(
                "INSERT OR REPLACE INTO items VALUES (?1,?2)",
                params![item.id, serde_json::to_string(&row)?],
            )?;
        }
        if remember_revision {
            tx.execute(
                "INSERT OR REPLACE INTO settings VALUES ('revision',?1)",
                [serde_json::to_string(&manifest.revision)?],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Read an immutable portable revision by identifier.
    fn history_revision(&self, revision: &str) -> Result<Manifest> {
        Uuid::parse_str(revision)?;
        let path = self
            .root()?
            .join(".dropboxmate/history")
            .join(format!("{revision}.json"));
        let manifest = self.portable(Some(&path))?;
        ensure!(
            manifest.revision == revision,
            "Portable history revision does not match its filename"
        );
        Ok(manifest)
    }

    fn ancestors(&self, start: &Manifest) -> Result<BTreeSet<String>> {
        let mut seen = BTreeSet::new();
        let mut pending = start.parents.clone();
        while let Some(revision) = pending.pop() {
            if seen.insert(revision.clone()) {
                let ancestor = self.history_revision(&revision)?;
                ensure!(
                    ancestor.environment == start.environment,
                    "Portable history spans different environments"
                );
                pending.extend(ancestor.parents);
            }
        }
        Ok(seen)
    }

    /// Merge compatible published branches automatically when no file operation is active.
    pub fn reconcile_portable_branches(&mut self) -> Result<()> {
        if self.get::<Environment>("environment")?.is_none() {
            return Ok(());
        }
        let Some(mut head) = self.read_manifest()? else {
            return Ok(());
        };
        let Some(local_revision) = self.get::<String>("revision")? else {
            return Ok(());
        };
        let branches = self.divergent_revisions(&head)?;
        let can_publish = !branches.is_empty()
            && (local_revision == head.revision || branches.contains(&local_revision));
        let can_adopt =
            branches.is_empty() && head.parents.len() > 1 && head.parents.contains(&local_revision);
        if !can_publish && !can_adopt {
            return Ok(());
        }
        let active: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE state IN ('running','paused','cancelling'))",
            [],
            |row| row.get(0),
        )?;
        if active {
            return Ok(());
        }
        let current = self
            .items()?
            .into_iter()
            .map(|row| (row.item.id.clone(), row))
            .collect::<BTreeMap<_, _>>();
        let local = self.history_revision(&local_revision)?;
        if local.environment != head.environment
            || current.len() != local.items.len()
            || local.items.iter().any(|item| {
                !current
                    .get(&item.id)
                    .is_some_and(|row| json!(row.item) == json!(item))
            })
        {
            return Ok(());
        }
        let Some(merged) = (if can_publish {
            self.merge_published_definitions(&head, &branches)?
        } else {
            Some(head.items.clone())
        }) else {
            return Ok(());
        };
        let mut paths = Vec::new();
        for item in &merged {
            let source_override = current.get(&item.id).and_then(|row| row.mapping_for(item));
            let row = Managed {
                item: item.clone(),
                enabled: false,
                awaiting_review: false,
                source_override,
                last_run: 0,
            };
            let (source, destination) = self.paths(&row)?;
            if (item.mode == Mode::Reference
                && storage_paths_overlap(&destination, &self.root()?.join(".dropboxmate")))
                || paths
                    .iter()
                    .any(|(other_source, other_dest): &(Option<PathBuf>, PathBuf)| {
                        storage_paths_overlap(&destination, other_dest)
                            || source
                                .as_ref()
                                .zip(other_source.as_ref())
                                .is_some_and(|(a, b)| storage_paths_overlap(a, b))
                    })
            {
                return Ok(());
            }
            paths.push((source, destination));
        }
        if self
            .read_manifest()?
            .as_ref()
            .map(|current| &current.revision)
            != Some(&head.revision)
            || self.divergent_revisions(&head)? != branches
        {
            return Ok(());
        }
        if can_publish {
            let previous = head.revision.clone();
            head.revision = Uuid::new_v4().to_string();
            head.writer = self.device.clone();
            head.parents = std::iter::once(previous).chain(branches).collect();
            head.items = merged;
            self.publish_manifest(&head)?;
        }
        self.apply_configuration(&head, Some(&local.environment), true)?;
        self.write_device()?;
        Ok(())
    }

    fn merge_published_definitions(
        &self,
        head: &Manifest,
        branches: &[String],
    ) -> Result<Option<Vec<Item>>> {
        let definitions = |revision: &Manifest| {
            revision
                .items
                .iter()
                .map(|item| (item.id.clone(), json!(item)))
                .collect::<BTreeMap<_, _>>()
        };
        let mut revisions = Vec::new();
        for branch in branches {
            let revision = self.history_revision(branch)?;
            ensure!(
                revision.environment == head.environment,
                "Portable branches belong to different environments"
            );
            revisions.push(revision);
        }
        if revisions
            .iter()
            .all(|revision| definitions(revision) == definitions(head))
        {
            return Ok(Some(head.items.clone()));
        }
        let mut common = self.ancestors(head)?;
        for revision in &revisions {
            common = common
                .intersection(&self.ancestors(revision)?)
                .cloned()
                .collect();
        }
        // Independent definitions require one unambiguous common baseline.
        let mut latest = common.clone();
        for revision in &common {
            for parent in self.history_revision(revision)?.parents {
                latest.remove(&parent);
            }
        }
        if latest.len() != 1 {
            return Ok(None);
        }
        let baseline = latest.first().context("No merge baseline")?;
        let base = self
            .history_revision(baseline)?
            .items
            .into_iter()
            .map(|item| (item.id.clone(), item))
            .collect::<BTreeMap<_, _>>();
        let mut changes = BTreeMap::<String, Option<Item>>::new();
        for items in
            std::iter::once(&head.items).chain(revisions.iter().map(|revision| &revision.items))
        {
            let items = items
                .iter()
                .map(|item| (&item.id, item))
                .collect::<BTreeMap<_, _>>();
            for id in base
                .keys()
                .chain(items.keys().copied())
                .collect::<BTreeSet<_>>()
            {
                let value = items.get(id).copied();
                if json!(value) == json!(base.get(id)) {
                    continue;
                }
                if let Some(existing) = changes.get(id) {
                    if json!(existing) != json!(value) {
                        return Ok(None);
                    }
                } else {
                    changes.insert(id.clone(), value.cloned());
                }
            }
        }
        let mut merged = base;
        for (id, item) in changes {
            if let Some(item) = item {
                merged.insert(id, item);
            } else {
                merged.remove(&id);
            }
        }
        Ok(Some(merged.into_values().collect()))
    }

    fn write_device(&self) -> Result<()> {
        let mappings = self.items()?.into_iter().map(|entry| {
            json!({"id": entry.item.id, "enabled": entry.enabled, "source_override": entry.source_override})
        }).collect::<Vec<_>>();
        let hostname = std::process::Command::new("/bin/hostname")
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            .unwrap_or_default();
        files::json(
            &self
                .root()?
                .join(".dropboxmate/devices")
                .join(format!("{}.json", self.device)),
            &json!({"schema":1,"device":self.device,"hostname":hostname,"os":std::env::consts::OS,
                "version":env!("CARGO_PKG_VERSION"),"last_seen":now(),"mappings":mappings}),
        )
    }

    fn import(&mut self) -> Result<Value> {
        let manifest = self
            .read_manifest()?
            .context("No existing Dropbox configuration")?;
        ensure!(
            self.items()?.is_empty(),
            "Import requires an empty local configuration"
        );
        let tx = self.db.transaction()?;
        for item in manifest.items {
            Uuid::parse_str(&item.id)?;
            files::relative(&item.destination)?;
            let data = serde_json::to_string(&Managed {
                item,
                enabled: false,
                awaiting_review: false,
                source_override: None,
                last_run: 0,
            })?;
            let row: Managed = serde_json::from_str(&data)?;
            tx.execute(
                "INSERT INTO items VALUES (?1,?2)",
                params![row.item.id, data],
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO settings VALUES ('revision',?1)",
            [serde_json::to_string(&manifest.revision)?],
        )?;
        tx.commit()?;
        self.write_device()?;
        Ok(json!(self.items()?))
    }

    fn inventory(&self, id: &str) -> Result<Inventory> {
        let raw: Option<String> = self
            .db
            .query_row("SELECT data FROM baseline WHERE item=?1", [id], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(raw
            .map(|data| serde_json::from_str(&data))
            .transpose()?
            .unwrap_or_default())
    }

    fn baseline(&self, id: &str, entries: &Inventory) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO baseline VALUES (?1,?2)",
            params![id, serde_json::to_string(entries)?],
        )?;
        Ok(())
    }

    /// Poll usual job controls without querying the database for each entry.
    fn periodic_checkpoint(&self) -> impl FnMut() -> Result<()> + '_ {
        Self::periodic_check(|| self.checkpoint())
    }

    /// Bound the delay between control checks while avoiding a query for each entry.
    fn periodic_check(mut check: impl FnMut() -> Result<()>) -> impl FnMut() -> Result<()> {
        let mut next_check = Instant::now();
        move || {
            if Instant::now() >= next_check {
                check()?;
                next_check = Instant::now() + Duration::from_millis(150);
            }
            Ok(())
        }
    }

    /// Scan a directory or file while responding to queue controls.
    fn scan(&self, path: &Path, exclude: &GlobSet) -> Result<Inventory> {
        files::scan_with_checkpoint(path, exclude, self.periodic_checkpoint())
    }

    /// Scan a destination when it exists, or start with an empty inventory.
    fn scan_optional(&self, path: &Path, exclude: &GlobSet) -> Result<Inventory> {
        self.scan_optional_scoped(path, Path::new(""), exclude)
    }

    /// Scan an optional subtree using exclusion paths relative to the managed item.
    fn scan_optional_scoped(
        &self,
        path: &Path,
        prefix: &Path,
        exclude: &GlobSet,
    ) -> Result<Inventory> {
        files::checked(path)?;
        match fs::symlink_metadata(path) {
            Ok(_) => files::scan_scoped_with_checkpoint(
                path,
                prefix,
                exclude,
                self.periodic_checkpoint(),
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Inventory::new()),
            Err(error) => Err(error.into()),
        }
    }

    fn entry(root: &Path, key: &Path) -> PathBuf {
        if key.as_os_str().is_empty() {
            root.to_owned()
        } else {
            root.join(key)
        }
    }

    /// Reuse an earlier destination only while both verified hard-link inputs still match.
    fn reuse_verified_hard_link(
        &self,
        original: &Path,
        source: &Path,
        target: &Path,
        expected: &str,
    ) -> Result<bool> {
        files::checked(original)?;
        files::checked(target)?;
        let mut checkpoint = self.periodic_checkpoint();
        let (digest, original_fingerprint) =
            files::hash_with_fingerprint(original, &mut checkpoint)?;
        if digest != expected {
            return Ok(false);
        }
        let (digest, source_fingerprint) = files::hash_with_fingerprint(source, &mut checkpoint)?;
        if digest != expected {
            return Ok(false);
        }
        fs::create_dir_all(target.parent().context("No destination parent")?)?;
        self.checkpoint()?;
        ensure!(
            files::matches_entry_fingerprint(source, &source_fingerprint),
            "The source changed during hard-link verification: {}",
            source.display()
        );
        ensure!(
            files::matches_entry_fingerprint(original, &original_fingerprint),
            "The destination changed during hard-link verification: {}",
            original.display()
        );
        Ok(fs::hard_link(original, target).is_ok())
    }

    fn transfer(
        &self,
        source: &Path,
        destination: &Path,
        entries: &Inventory,
        current: &Inventory,
    ) -> Result<()> {
        let mut bytes = 0_u64;
        let mut copied_files = 0_usize;
        let mut linked = BTreeMap::<(u64, u64), (PathBuf, String)>::new();
        let mut last_update = std::time::Instant::now();
        if let Some(job) = self.active.get() {
            let estimate = entries
                .iter()
                .filter(|(key, value)| *value != "directory" && current.get(*key) != Some(*value))
                .filter_map(|(key, _)| fs::metadata(Self::entry(source, key)).ok())
                .fold(0_u64, |total, metadata| {
                    total.saturating_add(metadata.len())
                });
            self.db.execute(
                "INSERT OR REPLACE INTO transfer_estimates VALUES (?1,?2)",
                params![job, estimate],
            )?;
        }
        for (index, (key, hash)) in entries.iter().enumerate() {
            self.checkpoint()?;
            let from = Self::entry(source, key);
            let to = Self::entry(destination, key);
            let metadata = if hash == "directory" {
                None
            } else {
                Some(fs::symlink_metadata(&from)?)
            };
            if current.get(key) != Some(hash) {
                let previous = current.get(key).map(String::as_str);
                if previous.is_none() {
                    files::require_destination_spelling(destination, key)?;
                }
                let alias = metadata
                    .as_ref()
                    .and_then(|meta| linked.get(&(meta.dev(), meta.ino())))
                    .filter(|(_, original_hash)| original_hash == hash && previous.is_none());
                let reused = if let Some((original, _)) = alias {
                    self.reuse_verified_hard_link(original, &from, &to, hash)?
                } else {
                    false
                };
                if !reused {
                    self.copy(&from, &to, hash, previous)?;
                }
                if let Some(metadata) = &metadata {
                    let size = metadata.len();
                    bytes = bytes.saturating_add(size);
                    if let Some(job) = self
                        .active
                        .get()
                        .filter(|_| copied_files < 100 || index + 1 == entries.len())
                    {
                        self.db.execute(
                            "INSERT OR REPLACE INTO job_files VALUES (?1,?2,?3,?4)",
                            params![job, index, from.to_string_lossy(), size],
                        )?;
                    }
                    copied_files += 1;
                }
            }
            if let Some(metadata) = metadata.filter(|meta| meta.nlink() > 1) {
                linked
                    .entry((metadata.dev(), metadata.ino()))
                    .or_insert((to, hash.clone()));
            }
            if let Some(job) = self.active.get().filter(|_| {
                index == 0
                    || index + 1 == entries.len()
                    || last_update.elapsed() >= std::time::Duration::from_millis(250)
            }) {
                self.db.execute(
                    "INSERT OR REPLACE INTO progress VALUES (?1,?2,?3,?4,?5)",
                    params![job, entries.len(), index + 1, bytes, from.to_string_lossy()],
                )?;
                last_update = std::time::Instant::now();
            }
        }
        Ok(())
    }

    /// Read an active job's state and stop before another filesystem operation if cancelled.
    fn checked_job_state(&self, job: i64) -> Result<String> {
        let state: String = self
            .db
            .query_row("SELECT state FROM jobs WHERE id=?1", [job], |row| row.get(0))?;
        ensure!(
            state != "cancelling",
            "Cancelled between filesystem operations"
        );
        Ok(state)
    }

    /// Check cancellation without waiting on pause during the final release check.
    fn check_cancellation(&self) -> Result<()> {
        if let Some(job) = self.active.get() {
            self.checked_job_state(job)?;
        }
        Ok(())
    }

    fn checkpoint(&self) -> Result<()> {
        if let Some(job) = self.active.get() {
            loop {
                let state = self.checked_job_state(job)?;
                if !self.get::<bool>("paused")?.unwrap_or(false) && !self.battery_pause()? {
                    if state == "paused" {
                        self.db.execute(
                            "UPDATE jobs SET state='running' WHERE id=?1 AND state='paused'",
                            [job],
                        )?;
                    }
                    break;
                }
                if state == "running" {
                    self.db.execute(
                        "UPDATE jobs SET state='paused' WHERE id=?1 AND state='running'",
                        [job],
                    )?;
                }
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
        }
        Ok(())
    }

    /// Locate the item’s history independently of its current managed destination.
    fn recovery_directory(&self, id: &str) -> Result<PathBuf> {
        Ok(self.root()?.join("Recovery").join(id))
    }

    fn recovery(&self, id: &str) -> Result<PathBuf> {
        Ok(self.recovery_directory(id)?.join(Uuid::new_v4().to_string()))
    }

    fn recover_entry(&self, id: &str, path: &Path, digest: &str) -> Result<PathBuf> {
        let target = self
            .recovery(id)?
            .join(path.file_name().context("Missing file name")?);
        if digest == "directory" {
            let contents = files::scan(path, &GlobSet::empty())?;
            self.transfer(path, &target, &contents, &Inventory::new())?;
            ensure!(
                files::scan(&target, &GlobSet::empty())? == contents,
                "Directory recovery verification failed"
            );
        } else {
            self.copy(path, &target, digest, None)?;
        }
        Ok(target)
    }

    fn backup(&self, managed: &Managed, source: &Path, destination: &Path) -> Result<()> {
        let exclude = Self::exclusions(&managed.item)?;
        let local = self.scan(source, &exclude)?;
        let remote = self.scan_optional(destination, &exclude)?;
        files::check_backup_destination(destination, &local, &remote, self.periodic_checkpoint())?;
        for (key, hash) in &remote {
            if hash != "directory" && local.get(key).is_some_and(|local| local != hash) {
                self.recover_backup_entry(&managed.item.id, destination, key, hash)?;
            }
        }
        self.transfer(source, destination, &local, &remote)?;
        let baseline = self.inventory(&managed.item.id)?;
        for (key, hash) in baseline.iter().rev() {
            self.checkpoint()?;
            if !key.as_os_str().is_empty()
                && hash == "directory"
                && !local.contains_key(key)
                && remote.get(key) == Some(hash)
                && matches!(managed.item.deletion, Deletion::Mirror)
            {
                Self::prune_empty(&Self::entry(destination, key))?;
            }
            if !key.as_os_str().is_empty()
                && hash != "directory"
                && !local.contains_key(key)
                && remote.get(key) == Some(hash)
            {
                let target = Self::entry(destination, key);
                match managed.item.deletion {
                    Deletion::Preserve => {}
                    Deletion::Retain => {
                        // An interrupted job can record a deletion before saving the new baseline.
                        self.db.execute(
                            "INSERT INTO retained_deletions VALUES (?1,?2,?3,?4)
                             ON CONFLICT(item,path) DO UPDATE SET hash=excluded.hash, observed=excluded.observed
                             WHERE retained_deletions.hash<>excluded.hash",
                            params![
                                managed.item.id,
                                key.to_str().context("Unsupported retained filename")?,
                                hash,
                                now()
                            ],
                        )?;
                    }
                    Deletion::Recover => {
                        self.recover_backup_entry(&managed.item.id, destination, key, hash)?;
                        self.remove_verified_file(
                            &target,
                            hash,
                            "Destination changed during recovery",
                        )?;
                    }
                    Deletion::Mirror => {
                        self.remove_verified_file(
                            &target,
                            hash,
                            "Destination changed before deletion",
                        )?;
                    }
                }
            }
        }
        if matches!(managed.item.deletion, Deletion::Retain) {
            self.expire_retention(managed, destination, &local, &remote)?;
        }
        self.baseline(&managed.item.id, &local)
    }

    /// Reconcile a coalesced set of regular files. Fall back to a full scan after structural changes.
    fn incremental(
        &self,
        managed: &Managed,
        source: &Path,
        destination: &Path,
        paths: Vec<PathBuf>,
    ) -> Result<()> {
        ensure!(
            managed.item.mode == Mode::Backup && managed.runs_automatically(),
            "Incremental jobs require an active backup"
        );
        files::checked(source)?;
        let exclude = Self::exclusions(&managed.item)?;
        let mut checkpoint = self.periodic_checkpoint();
        let mut entries = Inventory::new();
        for relative in paths {
            files::relative(&relative)?;
            if relative.ancestors().any(|path| exclude.is_match(path)) {
                continue;
            }
            let from = source.join(&relative);
            if !from.is_file() || fs::symlink_metadata(&from)?.is_symlink() {
                return self.backup(managed, source, destination);
            }
            files::checked(&from)?;
            files::require_destination_spelling(destination, &relative)?;
            entries.insert(relative, files::hash_with_checkpoint(&from, &mut checkpoint)?);
        }
        let mut current = Inventory::new();
        for relative in entries.keys() {
            let target = destination.join(relative);
            let metadata = files::checked(&target).and_then(|path| Ok(fs::symlink_metadata(path)?));
            match metadata {
                Ok(metadata) if metadata.is_dir() => {
                    return self.backup(managed, source, destination);
                }
                Ok(_) => {
                    current.insert(
                        relative.clone(),
                        files::hash_with_checkpoint(&target, &mut checkpoint)?,
                    );
                }
                Err(error) => match error.downcast_ref::<io::Error>().map(io::Error::kind) {
                    Some(io::ErrorKind::NotFound) => {}
                    Some(io::ErrorKind::NotADirectory) => {
                        return self.backup(managed, source, destination);
                    }
                    _ => return Err(error),
                },
            }
        }
        for (relative, previous) in &current {
            if entries.get(relative) != Some(previous) {
                self.recover_backup_entry(&managed.item.id, destination, relative, previous)?;
            }
        }
        self.transfer(source, destination, &entries, &current)?;
        let id = &managed.item.id;
        let mut baseline = self.inventory(id)?;
        let transaction = self.db.unchecked_transaction()?;
        {
            let mut clear = transaction
                .prepare("DELETE FROM retained_deletions WHERE item=?1 AND path=?2")?;
            for path in entries.keys() {
                clear.execute(params![id, path.to_str()])?;
            }
        }
        baseline.extend(entries);
        self.baseline(id, &baseline)?;
        transaction.commit()?;
        Ok(())
    }

    fn expire_retention(
        &self,
        managed: &Managed,
        destination: &Path,
        local: &Inventory,
        remote: &Inventory,
    ) -> Result<()> {
        let id = &managed.item.id;
        let retention = managed
            .item
            .retention_seconds
            .unwrap_or(DEFAULT_RETENTION_SECONDS);
        let mut statement = self
            .db
            .prepare("SELECT path,hash,observed FROM retained_deletions WHERE item=?1")?;
        let entries = statement
            .query_map([id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (key, hash, observed) in entries {
            self.checkpoint()?;
            let path = Path::new(&key);
            files::relative(path)?;
            if !local.contains_key(path) && remote.get(path) == Some(&hash) {
                if now().saturating_sub(observed) < retention {
                    continue;
                }
                let target = Self::entry(destination, path);
                self.recover_backup_entry(id, destination, path, &hash)?;
                self.remove_verified_file(
                    &target,
                    &hash,
                    "Retained backup changed during recovery",
                )?;
            }
            self.db.execute(
                "DELETE FROM retained_deletions WHERE item=?1 AND path=?2",
                params![id, key],
            )?;
        }
        Ok(())
    }

    /// Verify a file with job control and check once more before deleting it.
    fn remove_verified_file(&self, path: &Path, digest: &str, mismatch: &str) -> Result<()> {
        ensure!(
            files::hash_with_checkpoint(path, &mut self.periodic_checkpoint())? == digest,
            "{mismatch}"
        );
        self.checkpoint()?;
        fs::remove_file(path)?;
        Ok(())
    }

    /// Prune only empty directories so new, excluded or conflicted files are preserved.
    fn prune_empty(path: &Path) -> Result<bool> {
        let path = files::checked(path)?;
        match fs::remove_dir(path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Load the versions recorded when a sync conflict was first detected.
    fn sync_conflict(&self, id: &str, path: &Path) -> Result<Option<Conflict>> {
        let recorded: Option<String> = self
            .db
            .query_row(
                "SELECT data FROM conflicts WHERE item=?1 AND path=?2",
                params![id, path.to_str().context("Unsupported file name")?],
                |row| row.get(0),
            )
            .optional()?;
        Ok(recorded
            .map(|data| serde_json::from_str(&data))
            .transpose()?)
    }

    /// Load conflicts once so reconciliation includes records without a live inventory entry.
    fn recorded_sync_conflicts(&self, id: &str) -> Result<BTreeMap<PathBuf, Conflict>> {
        let mut query = self
            .db
            .prepare("SELECT path,data FROM conflicts WHERE item=?1")?;
        query
            .query_map([id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .map(|row| {
                let (path, data) = row?;
                Ok((PathBuf::from(path), serde_json::from_str(&data)?))
            })
            .collect()
    }

    /// Check the recorded conflict and its current exclusions before offering a resolution.
    fn review_sync_resolution(
        &self,
        managed: &Managed,
        path: &Path,
        choice: &Resolution,
    ) -> Result<(Conflict, GlobSet)> {
        if !path.as_os_str().is_empty() {
            files::relative(path)?;
        }
        let excludes = Self::exclusions(&managed.item)?;
        ensure!(
            !files::excluded_path(path, &excludes),
            "This conflict is excluded. Remove the exclusion to verify and resolve it."
        );
        let conflict = self
            .sync_conflict(&managed.item.id, path)?
            .context("This sync conflict is no longer recorded.")?;
        conflict.check_resolution(choice)?;
        Ok((conflict, excludes))
    }

    fn sync(&self, managed: &Managed, source: &Path, destination: &Path) -> Result<()> {
        let exclude = Self::exclusions(&managed.item)?;
        let local = self.scan(source, &exclude)?;
        let remote = self.scan_optional(destination, &exclude)?;
        let id = &managed.item.id;
        let baseline = self.inventory(id)?;
        ensure!(
            !remote.is_empty() || baseline.is_empty(),
            "Dropbox destination is unavailable"
        );
        let conflicts = self.recorded_sync_conflicts(id)?;
        let keys: BTreeSet<_> = local
            .keys()
            .chain(remote.keys())
            .chain(baseline.keys())
            .chain(conflicts.keys())
            .collect();
        let mut next = baseline.clone();
        let mut prune = Vec::new();
        let mut blocked = BTreeSet::<PathBuf>::new();
        let mut copied = Vec::new();
        let mut resolved = Vec::new();
        for key in keys {
            if key
                .ancestors()
                .skip(1)
                .any(|ancestor| blocked.contains(ancestor))
            {
                continue;
            }
            self.checkpoint()?;
            let path = key.to_str().context("Unsupported file name")?;
            let (left, right, old) = (local.get(key), remote.get(key), baseline.get(key));
            let a = Self::entry(source, key);
            let b = Self::entry(destination, key);
            let folder = left.is_some_and(|value| value == "directory")
                || right.is_some_and(|value| value == "directory");
            let recorded = conflicts.get(key);
            if let Some(recorded) = recorded {
                if files::excluded_path(key, &exclude) {
                    continue;
                }
                let matches =
                    left == right && (!folder || subtree(&local, key).eq(subtree(&remote, key)));
                if !matches {
                    if folder || recorded.is_structural() {
                        blocked.insert(key.clone());
                    }
                    continue;
                }
            }
            if left == right {
                if let Some(value) = left {
                    next.insert(key.clone(), value.clone());
                } else {
                    next.remove(key);
                }
                if recorded.is_some() {
                    resolved.push(path);
                }
            } else if (left != old && right != old)
                || (left.is_some()
                    && right.is_some()
                    && left.is_some_and(|value| value == "directory")
                        != right.is_some_and(|value| value == "directory"))
            {
                if folder {
                    blocked.insert(key.clone());
                }
                let digest = right.or(left).context("Missing conflicting file")?;
                let preserved =
                    self.recover_entry(id, if right.is_some() { &b } else { &a }, digest)?;
                let conflict = Conflict {
                    local: left.cloned(),
                    dropbox: right.cloned(),
                    preserved,
                };
                self.db.execute(
                    "INSERT INTO conflicts VALUES (?1,?2,?3)",
                    params![id, path, serde_json::to_string(&conflict)?],
                )?;
            } else {
                let (from, to, root, digest) = if left != old {
                    (&a, &b, destination, left)
                } else {
                    (&b, &a, source, right)
                };
                if old.is_none() && digest.is_some() {
                    files::require_destination_spelling(root, key)?;
                }
                if digest.is_none() && old.is_some_and(|value| value == "directory") {
                    if !key.as_os_str().is_empty() {
                        prune.push((key.clone(), to.to_owned()));
                    }
                    continue;
                }
                self.sync_entry(id, from, to, digest, old)?;
                if let Some(value) = digest {
                    next.insert(key.clone(), value.clone());
                    // Bound the extra verification for typical small-file watcher bursts.
                    if managed.watches_changes()
                        && value != "directory"
                        && copied.len() < MAX_SYNC_ECHO_FILES
                    {
                        copied.push((key, value));
                    }
                } else {
                    next.remove(key);
                }
            }
        }
        for (key, directory) in prune.into_iter().rev() {
            if Self::prune_empty(&directory)? {
                next.remove(&key);
            }
        }
        let transaction = self.db.unchecked_transaction()?;
        self.baseline(id, &next)?;
        if !resolved.is_empty() {
            let mut remove =
                transaction.prepare("DELETE FROM conflicts WHERE item=?1 AND path=?2")?;
            for path in resolved {
                remove.execute(params![id, path])?;
            }
        }
        transaction.commit()?;
        self.record_sync_echoes(id, source, destination, copied);
        Ok(())
    }

    /// Remember verified file pairs from a sync without reading content in the watcher.
    fn record_sync_echoes(
        &self,
        id: &str,
        source: &Path,
        destination: &Path,
        copied: Vec<(&PathBuf, &String)>,
    ) {
        let files = copied
            .into_iter()
            .filter_map(|(key, digest)| {
                let local = files::verify_small_file(&Self::entry(source, key), digest).ok()??;
                let remote =
                    files::verify_small_file(&Self::entry(destination, key), digest).ok()??;
                Some((key.clone(), (local, remote)))
            })
            .collect::<BTreeMap<_, _>>();
        if !files.is_empty()
            && let Ok(mut echoes) = self.sync_echoes.lock()
        {
            echoes.retain(|_, entry| entry.recorded.elapsed() < SYNC_ECHO_TTL);
            echoes.insert(
                id.to_owned(),
                SyncEchoes {
                    recorded: Instant::now(),
                    files,
                },
            );
        }
    }

    fn sync_entry(
        &self,
        id: &str,
        from: &Path,
        to: &Path,
        value: Option<&String>,
        old: Option<&String>,
    ) -> Result<()> {
        if let Some(value) = value {
            self.copy(from, to, value, old.map(String::as_str))?;
        } else if let Some(old) = old.filter(|value| *value != "directory") {
            self.recover_entry(id, to, old)?;
            self.remove_verified_file(to, old, "File changed before deletion")?;
        }
        Ok(())
    }

    /// Resolve a recorded conflict and update its baseline together with its removal.
    fn resolve_conflict(
        &self,
        managed: &Managed,
        source: &Path,
        destination: &Path,
        path: &Path,
        choice: &Resolution,
    ) -> Result<()> {
        let id = &managed.item.id;
        let (conflict, excludes) = self.review_sync_resolution(managed, path, choice)?;
        let first = Self::entry(source, path);
        let second = Self::entry(destination, path);
        let mut inventory = self.inventory(id)?;
        inventory.retain(|entry, _| !entry.starts_with(path));
        if matches!(choice, Resolution::Manual) {
            let left = self.scan_optional_scoped(&first, path, &excludes)?;
            let right = self.scan_optional_scoped(&second, path, &excludes)?;
            ensure!(
                left == right,
                "Make the tracked content match in both locations before clearing the conflict."
            );
            self.checkpoint()?;
            inventory.extend(
                left.into_iter()
                    .map(|(relative, digest)| (Self::entry(path, &relative), digest)),
            );
        } else {
            let digest = |path: &Path| -> Result<Option<String>> {
                Ok(self
                    .scan_optional(path, &GlobSet::empty())?
                    .remove(Path::new("")))
            };
            let (left, right) = (digest(&first)?, digest(&second)?);
            ensure!(
                left == conflict.local && right == conflict.dropbox,
                "A conflicting file changed; reconcile manually"
            );
            let next = match choice {
                Resolution::Local | Resolution::Both => {
                    self.sync_entry(id, &first, &second, left.as_ref(), right.as_ref())?;
                    left
                }
                Resolution::Dropbox => {
                    self.sync_entry(id, &second, &first, right.as_ref(), left.as_ref())?;
                    right
                }
                Resolution::Manual => unreachable!(),
            };
            if let Some(value) = next {
                inventory.insert(path.to_owned(), value);
            }
        }
        let conflicts = self.recorded_sync_conflicts(id)?;
        let transaction = self.db.unchecked_transaction()?;
        self.baseline(id, &inventory)?;
        {
            let mut remove =
                transaction.prepare("DELETE FROM conflicts WHERE item=?1 AND path=?2")?;
            for (entry, _) in subtree(&conflicts, path) {
                if !files::excluded_path(entry, &excludes) {
                    remove.execute(params![id, entry.to_str().context("Unsupported file name")?])?;
                }
            }
        }
        transaction.commit()?;
        Ok(())
    }

    fn restore(&self, destination: &Path, target: &Path) -> Result<()> {
        self.restore_with_publication(destination, target, files::publish_new)
    }

    /// Verify the restore stage before handing it to the caller's exclusive publication.
    fn restore_with_publication(
        &self,
        destination: &Path,
        target: &Path,
        publish: impl FnOnce(&Path, &Path) -> Result<()>,
    ) -> Result<()> {
        let target = files::checked(target)?;
        ensure!(
            !storage_paths_overlap(&target, &self.environment()?.dropbox)
                && !storage_paths_overlap(&target, &self.state),
            "Restore target overlaps Dropbox or operational state"
        );
        ensure!(!target.exists(), "Restore target already exists");
        let exclude = GlobSet::empty();
        let entries = self.scan(destination, &exclude)?;
        let parent = target.parent().context("Invalid restore target")?;
        let stage = parent.join(format!(".dropboxmate-restore-{}", Uuid::new_v4()));
        let result = (|| {
            self.transfer(destination, &stage, &entries, &Inventory::new())?;
            ensure!(
                self.scan(&stage, &exclude)? == entries,
                "Restore verification failed"
            );
            self.checkpoint()?;
            publish(&stage, &target)
        })();
        if result.is_err() {
            if stage.is_dir() {
                let _ = fs::remove_dir_all(&stage);
            } else {
                let _ = fs::remove_file(&stage);
            }
        }
        result
    }

    fn link(&self, managed: &Managed, source: &Path, destination: &Path) -> Result<()> {
        if fs::read_link(source).ok().as_deref() == Some(destination) {
            ensure!(destination.exists(), "The link destination is unavailable");
            return Ok(());
        }
        ensure!(
            managed.item.exclusions.is_empty(),
            "Linked storage requires all source contents"
        );
        let home = PathBuf::from(std::env::var_os("HOME").context("HOME is unavailable")?);
        let safe = source.starts_with(&home)
            && !source.starts_with(home.join("Library"))
            && !source.starts_with(home.join("Applications"));
        ensure!(
            safe || source.starts_with("/private/tmp"),
            "Choose a regular user folder for linked storage"
        );
        let exclude = GlobSet::empty();
        let retained = source.with_file_name(format!(".dropboxmate-original-{}", managed.item.id));
        if matches!(fs::symlink_metadata(source), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            && retained.exists()
        {
            ensure!(
                self.scan(&retained, &exclude)? == self.scan(destination, &exclude)?,
                "Interrupted link retained its original. Compare it with the Dropbox copy before proceeding."
            );
            self.checkpoint()?;
            symlink(destination, source)?;
            ensure!(
                source.canonicalize()? == destination,
                "Could not verify the recovered link"
            );
            return Ok(());
        }
        let local = self.scan(source, &exclude)?;
        let remote = self.scan_optional(destination, &exclude)?;
        ensure!(
            remote
                .iter()
                .all(|(key, digest)| local.get(key) == Some(digest)),
            "Dropbox destination contains different content"
        );
        self.transfer(source, destination, &local, &remote)?;
        ensure!(
            self.scan(destination, &exclude)? == local && self.scan(source, &exclude)? == local,
            "Link verification failed"
        );
        ensure!(
            !retained.exists(),
            "An earlier original is retained at {}",
            retained.display()
        );
        self.checkpoint()?;
        fs::rename(source, &retained)?;
        if let Err(error) = symlink(destination, source) {
            fs::rename(retained, source)?;
            return Err(error.into());
        }
        ensure!(
            source.canonicalize()? == destination,
            "Link could not be verified; original retained at {}",
            retained.display()
        );
        Ok(())
    }

    /// Replace a managed link with verified files and preserve the held entry across retries.
    fn unlink(&self, id: &str, source: &Path, destination: &Path) -> Result<()> {
        self.unlink_with_publication(id, source, destination, files::publish_new)
    }

    /// Publish a verified reversal while protecting the original link against collisions.
    fn unlink_with_publication(
        &self,
        id: &str,
        source: &Path,
        destination: &Path,
        publish: impl FnOnce(&Path, &Path) -> Result<()>,
    ) -> Result<()> {
        let parent = source.parent().context("Source link has no parent folder")?;
        files::checked(parent)?;
        let held = source.with_file_name(format!(".dropboxmate-link-{id}"));
        let interrupted = match fs::symlink_metadata(&held) {
            Ok(_) => {
                ensure!(
                    fs::symlink_metadata(source)
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                        && fs::read_link(&held).ok().as_deref() == Some(destination),
                    "An earlier reversal left an original at {}. Check both paths before retrying.",
                    held.display()
                );
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        ensure!(
            interrupted || fs::read_link(source).ok().as_deref() == Some(destination),
            "Source is not the expected link"
        );
        let stage = source.with_file_name(format!(".dropboxmate-unlink-{id}-{}", Uuid::new_v4()));
        self.restore(destination, &stage)?;
        let staged = fs::symlink_metadata(&stage)?;
        let staged_identity = (staged.dev(), staged.ino());
        let result = (|| {
            self.checkpoint()?;
            files::checked(&stage)?;
            let current = fs::symlink_metadata(&stage)?;
            ensure!(
                (current.dev(), current.ino()) == staged_identity,
                "Staged restore changed before publication"
            );
            if !interrupted {
                ensure!(
                    fs::read_link(source).ok().as_deref() == Some(destination),
                    "Source link changed during restore"
                );
                files::publish_new(source, &held)?;
            }
            let publish = (|| {
                ensure!(
                    fs::read_link(&held).ok().as_deref() == Some(destination),
                    "Source link changed during restore"
                );
                publish(&stage, source)
            })();
            if let Err(error) = publish {
                if interrupted {
                    return Err(error).with_context(|| {
                        format!("An earlier reversal left an original at {}", held.display())
                    });
                }
                files::publish_new(&held, source).with_context(|| {
                    format!(
                        "Could not return the original from {} to {}",
                        held.display(),
                        source.display()
                    )
                })?;
                return Err(error);
            }
            if fs::read_link(&held).ok().as_deref() == Some(destination) {
                let _ = fs::remove_file(held);
            }
            Ok(())
        })();
        if result.is_err()
            && let Ok(current) = fs::symlink_metadata(&stage)
            && (current.dev(), current.ino()) == staged_identity
        {
            if current.is_dir() {
                let _ = fs::remove_dir_all(&stage);
            } else {
                let _ = fs::remove_file(&stage);
            }
        }
        result
    }

    /// Record a local Unmanage publication before moving the verified entry into place.
    fn publish_unmanage_path(
        &self,
        id: &str,
        source: &Path,
        destination: &Path,
        staged: &Path,
        target: &Path,
    ) -> Result<()> {
        let job = self.active.get().context("Operation requires a job")?;
        let metadata = fs::symlink_metadata(staged)?;
        if staged == source {
            ensure!(
                metadata.is_symlink() && fs::read_link(source)?.as_path() == destination,
                "The local path no longer contains the expected managed link."
            );
        }
        let change = UnmanagePathChange {
            source: source.to_owned(),
            destination: destination.to_owned(),
            published: target.to_owned(),
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        let data = serde_json::to_string(&change)?;
        let previous: Option<String> = self
            .db
            .query_row(
                "SELECT data FROM unmanage_path WHERE item=?1 AND job=?2",
                params![id, job],
                |row| row.get(0),
            )
            .optional()?;
        self.checkpoint()?;
        ensure!(
            self.db.execute(
                "INSERT INTO unmanage_path (item,job,data) VALUES (?1,?2,?3)
                 ON CONFLICT(item) DO UPDATE SET data=excluded.data WHERE job=excluded.job",
                params![id, job, data],
            )? == 1,
            "Retry the pending Unmanage operation from Activity."
        );
        let restore_receipt = || -> Result<()> {
            if let Some(previous) = &previous {
                self.db.execute(
                    "UPDATE unmanage_path SET data=?4 WHERE item=?1 AND job=?2 AND data=?3",
                    params![id, job, data, previous],
                )?;
            } else {
                self.db.execute(
                    "DELETE FROM unmanage_path WHERE item=?1 AND job=?2 AND data=?3",
                    params![id, job, data],
                )?;
            }
            Ok(())
        };
        if let Err(error) = files::publish_new(staged, target) {
            restore_receipt()?;
            return Err(error)
                .with_context(|| format!("Could not update the local path {}.", target.display()));
        }
        if !change.matches_published()? {
            if staged == source {
                files::publish_new(target, staged).with_context(|| {
                    format!(
                        "The local path changed. The moved entry is still at {}.",
                        target.display()
                    )
                })?;
                restore_receipt()?;
            }
            anyhow::bail!("The local entry changed during Unmanage.");
        }
        Ok(())
    }

    /// Resume a previously published local path change only for the same job and registration.
    fn published_unmanage_path(
        &self,
        id: &str,
        source: &Path,
        destination: &Path,
        published: &Path,
    ) -> Result<Option<UnmanagePathChange>> {
        let pending: Option<(i64, String)> = self
            .db
            .query_row(
                "SELECT job,data FROM unmanage_path WHERE item=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((job, data)) = pending else {
            return Ok(None);
        };
        let change: UnmanagePathChange = serde_json::from_str(&data)?;
        ensure!(
            Some(job) == self.active.get()
                && change.source == source
                && change.destination == destination
                && change.published == published,
            "The managed paths changed since Unmanage started. Review this item's paths."
        );
        Ok(change.matches_published()?.then_some(change))
    }

    /// Make the requested local path change and remove its registration when export succeeds.
    fn unmanage_local_path(
        &self,
        managed: &Managed,
        source: &Path,
        destination: &Path,
        remove_link: bool,
    ) -> Result<()> {
        files::checked(source.parent().context("Local path has no parent folder")?)?;
        let id = &managed.item.id;
        let job = self.active.get().context("Operation requires a job")?;
        let held =
            remove_link.then(|| source.with_file_name(format!(".dropboxmate-unmanage-{id}-{job}")));
        let published = held.as_deref().unwrap_or(source);
        let already_published = self
            .published_unmanage_path(id, source, destination, published)?
            .is_some();
        if let Some(held) = &held {
            ensure!(
                managed.item.mode == Mode::Linked && destination.exists(),
                "The managed link or its destination is unavailable"
            );
            if !already_published {
                self.publish_unmanage_path(id, source, destination, source, held)?;
            }
            ensure!(
                fs::read_link(held).ok().as_deref() == Some(destination)
                    && fs::symlink_metadata(source)
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
                "The local path changed while removing the link. The held entry is at {}.",
                held.display()
            );
        } else if !already_published {
            let publish = |staged: &Path, target: &Path| {
                self.publish_unmanage_path(id, source, destination, staged, target)
            };
            if managed.item.mode == Mode::Linked {
                self.unlink_with_publication(id, source, destination, publish)?;
            } else {
                self.restore_with_publication(destination, source, publish)?;
            }
        }
        let change = self
            .published_unmanage_path(id, source, destination, published)?
            .context("The local path changed before Unmanage could finish.")?;
        self.unregister(id).context(
            "The local path changed. Retry Unmanage after Dropbox configuration can be written.",
        )?;
        if let Some(held) = held
            && change.matches_published().unwrap_or_default()
            && fs::read_link(&held).ok().as_deref() == Some(destination)
        {
            let _ = fs::remove_file(held);
        }
        Ok(())
    }

    /// Recheck both verified locations before the final deletion without another pause wait.
    fn verify_release_inputs(
        &self,
        (dropbox_path, dropbox): (&Path, &files::VerifiedInventory),
        original: Option<(&Path, &files::VerifiedInventory)>,
    ) -> Result<()> {
        self.checkpoint()?;
        let mut cancel = Self::periodic_check(|| self.check_cancellation());
        dropbox
            .confirm(dropbox_path, &mut cancel)
            .context("The Dropbox copy changed during release.")?;
        if let Some((path, verification)) = original {
            verification
                .confirm(path, &mut cancel)
                .context("The original changed during release.")?;
        }
        self.check_cancellation()
    }

    /// Release the original only after recording the exact inventory approved by the user.
    fn release_archive(&self, managed: &Managed, source: &Path, destination: &Path) -> Result<()> {
        let retained = source.with_file_name(format!(".dropboxmate-archive-{}", managed.item.id));
        let id = &managed.item.id;
        let excludes = GlobSet::empty();
        let remote = self.scan(destination, &excludes)?;
        let verify_remote = |approved: &Inventory,
                             original: Option<&files::VerifiedInventory>|
         -> Result<()> {
            self.checkpoint()?;
            let archive = files::scan_verified(destination, self.periodic_checkpoint())?;
            ensure!(
                &archive.contents == approved,
                "The Dropbox archive changed during release. Archive it again and confirm the upload before retrying."
            );
            self.verify_release_inputs(
                (destination, &archive),
                original.map(|verification| (retained.as_path(), verification)),
            )
        };
        let approval: Option<String> = self
            .db
            .query_row(
                "SELECT inventory FROM archive_release WHERE item=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let has_staged_original = if source.exists() {
            ensure!(
                !retained.exists(),
                "An earlier archive is retained for recovery"
            );
            let entries = self.scan(source, &excludes)?;
            if remote != entries {
                ensure!(
                    !remote.keys().any(|path| !entries.contains_key(path)),
                    "The Dropbox archive contains additional files or folders. Release requires \
                     the same entries in both locations. Review the Dropbox contents before retrying."
                );
                anyhow::bail!(
                    "The Dropbox archive differs from the original. Archive it again and \
                     confirm the upload before retrying."
                );
            }
            self.checkpoint()?;
            self.db.execute(
                "INSERT OR REPLACE INTO archive_release VALUES (?1,?2)",
                params![id, serde_json::to_string(&entries)?],
            )?;
            files::publish_new(source, &retained)?;
            let verified =
                files::scan_verified(&retained, self.periodic_checkpoint()).and_then(|current| {
                    ensure!(
                        current.contents == entries,
                        "Original changed while preparing release"
                    );
                    verify_remote(&entries, Some(&current))
                });
            if let Err(error) = verified {
                files::publish_new(&retained, source).with_context(|| {
                    format!(
                        "Could not return the original from {} to {}",
                        retained.display(),
                        source.display()
                    )
                })?;
                return Err(error);
            }
            true
        } else {
            let approved: Inventory = serde_json::from_str(
                &approval
                    .context("Original unavailable and no approved archive release was recorded")?,
            )?;
            ensure!(
                remote == approved,
                "Dropbox changed since the archive release was approved"
            );
            let original = retained
                .exists()
                .then(|| files::scan_verified(&retained, self.periodic_checkpoint()))
                .transpose()?;
            if let Some(original) = &original {
                ensure!(
                    original
                        .contents
                        .iter()
                        .all(|(path, digest)| approved.get(path) == Some(digest)),
                    "Interrupted release retained files that differ from the approved archive"
                );
            }
            verify_remote(&approved, original.as_ref()).with_context(|| {
                format!(
                    "Could not finish the interrupted release. Check {} for the staged original.",
                    retained.display()
                )
            })?;
            original.is_some()
        };
        if has_staged_original {
            if retained.is_dir() {
                fs::remove_dir_all(retained)?;
            } else {
                fs::remove_file(retained)?;
            }
        } else {
            match fs::symlink_metadata(&retained) {
                Ok(_) => anyhow::bail!(
                    "An unexpected entry appeared at {} during release and was kept.",
                    retained.display()
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        self.db.execute(
            "INSERT OR REPLACE INTO archive_state VALUES (?1,?2,?3)",
            params![id, managed.last_run, now()],
        )?;
        Ok(())
    }

    /// Store a structured result for display alongside the durable job.
    fn job_result(&self, result: Value) -> Result<()> {
        let job = self.active.get().context("Operation requires a job")?;
        self.db.execute(
            "INSERT OR REPLACE INTO job_results VALUES (?1,?2)",
            params![job, serde_json::to_string(&result)?],
        )?;
        Ok(())
    }

    /// Review unsupported and offline entries without reading file contents.
    fn preflight(&self, managed: &Managed, source: &Path) -> Result<()> {
        ensure!(
            matches!(managed.item.mode, Mode::Backup | Mode::Sync | Mode::Archive),
            "Source checks require a backup, sync or archive item"
        );
        let exclude = Self::exclusions(&managed.item)?;
        let mut issues = Vec::new();
        let mut count = 0;
        let mut archive_blockers = 0;
        files::review_source(source, &exclude, |path, metadata, issue| {
            self.checkpoint()?;
            if let Some(reason) = issue {
                count += 1;
                let archivable = metadata.is_symlink() && reason == "Symbolic link";
                if !archivable {
                    archive_blockers += 1;
                }
                if issues.len() < 50 {
                    issues.push(files::SourceIssue {
                        path: path.to_string_lossy().into_owned(),
                        reason: reason.into(),
                        archivable,
                        excludable: files::relative(path).is_ok() && path.to_str().is_some(),
                    });
                }
            }
            Ok(())
        })?;
        self.job_result(json!({"source":source,"issues":issues,"count":count,"archive_blockers":archive_blockers}))
    }

    /// Save a verified compressed snapshot separately from the ordinary Dropbox copy.
    fn compressed_backup(&self, managed: &Managed, source: &Path) -> Result<()> {
        ensure!(
            managed.enabled
                && matches!(managed.item.mode, Mode::Backup | Mode::Sync | Mode::Archive),
            "Compressed backups require an active backup, sync or archive item"
        );
        let exclude = Self::exclusions(&managed.item)?;
        let job = self
            .active
            .get()
            .context("Compressed backup requires a job")?;
        let destination = self
            .compressed_folder(managed)?
            .join(format!("{}-{job}.tar.gz", self.device));
        let reserve = self
            .preferences()?
            .minimum_free_mib
            .saturating_mul(1024 * 1024);
        let stage = self.state.join(format!("compressed-{}", Uuid::new_v4()));
        fs::create_dir(&stage)?;
        let archive = stage.join("backup.tar.gz");
        let result = (|| -> Result<()> {
            files::compress(source, &exclude, &archive, reserve, || self.checkpoint())?;
            let digest = files::hash_with_checkpoint(&archive, &mut self.periodic_checkpoint())?;
            self.checkpoint()?;
            self.copy(&archive, &destination, &digest, None)?;
            self.job_result(json!({"archive":destination}))
        })();
        let _ = fs::remove_dir_all(stage);
        result
    }

    /// Locate compressed backups within the reserved application namespace.
    fn compressed_folder(&self, managed: &Managed) -> Result<PathBuf> {
        files::checked(
            &self
                .root()?
                .join(".dropboxmate")
                .join("compressed-backups")
                .join(&managed.item.id),
        )
    }

    /// Resolve the proposed Dropbox reference without changing the registered location.
    fn review_reference_remap(&self, managed: &Managed, target: &Path) -> Result<PathBuf> {
        ensure!(
            managed.item.mode == Mode::Reference,
            "Only Dropbox references can be remapped"
        );
        let mut proposal = managed.clone();
        proposal.item.destination = target.to_owned();
        let (source, destination) = self.paths(&proposal)?;
        self.validate_paths(&proposal, source.as_deref(), &destination, None)?;
        ensure!(destination.exists(), "Choose an existing Dropbox location");
        Ok(destination)
    }

    fn plan(&self, managed: &Managed, action: &Action) -> Result<Value> {
        let (source, mut destination) = self.paths(managed)?;
        let mut reference_target = None;
        let effects = match action {
            Action::Reconcile => match managed.item.mode {
                Mode::Backup => {
                    "Copy changed local files to Dropbox. Apply the configured deletion policy."
                }
                Mode::Sync => "Reconcile both locations. Preserve divergent changes for review.",
                Mode::Linked => {
                    "Verify the Dropbox copy and replace the source with a symbolic link. Retain the original beside the link for recovery."
                }
                Mode::Archive => {
                    "Copy and verify the archive locally. Keep the original until cloud confirmation."
                }
                Mode::Reference => "Check the registered Dropbox location.",
            },
            Action::UpdatePolicy { .. } => "Save the reviewed storage policy.",
            Action::ExcludePath { .. } => "Add the reviewed path to the policy exclusions.",
            Action::Preflight => {
                "Check the local source for unsupported or offline entries without reading contents."
            }
            Action::CompressedBackup => {
                "Create a separate .tar.gz snapshot in Dropbox. Preserve symbolic links as links, respect exclusions and keep the original."
            }
            Action::Incremental { .. } => {
                "Copy verified changes detected by the filesystem watcher."
            }
            Action::Restore { .. } => {
                "Verify and copy Dropbox content to a new local path. Keep the Dropbox copy."
            }
            Action::Verify => "Read and compare file contents.",
            Action::CommitArchive { .. } => {
                if managed.item.mode == Mode::Archive {
                    managed.check_archive_release_exclusions()?;
                }
                "Verify the archive against the original again before removing the original."
            }
            Action::Unlink => {
                "Restore verified ordinary files in place of the managed link. Keep the Dropbox copy."
            }
            Action::ReleaseLinkedOriginal => {
                "Compare the retained original with the linked Dropbox contents, then release the retained copy."
            }
            Action::Unmanage {
                remove_link,
                restore_original,
            } => match (remove_link, restore_original) {
                (true, _) => {
                    "Remove the verified symbolic link and its registration. Keep the Dropbox files."
                }
                (_, true) => {
                    "Restore verified content to the original location and remove the registration. Keep the Dropbox files."
                }
                _ => "Remove the registration. Keep the local and Dropbox files.",
            },
            Action::Transition { mode } => {
                (_, destination) = self.review_transition(managed, *mode, &destination)?;
                "Prepare the new storage location and retain the previous Dropbox copy."
            }
            Action::ConvertReference { .. } => {
                "Restore a verified local copy and register a managed destination. Retain the existing Dropbox content."
            }
            Action::RemapReference {
                destination: target,
            } => {
                reference_target = Some(self.review_reference_remap(managed, target)?);
                "Point this reference at a different existing Dropbox location. Keep both locations in place."
            }
            Action::Resolve { path, choice } => {
                self.review_sync_resolution(managed, path, choice)?;
                if matches!(choice, Resolution::Manual) {
                    "Confirm the tracked content matches in both locations and clear the conflict."
                } else {
                    "Apply the selected resolution to the recorded conflict."
                }
            }
        };
        let estimate = match action {
            Action::Restore { .. } | Action::ConvertReference { .. } => {
                files::logical_size(&destination).ok()
            }
            Action::Reconcile | Action::Transition { .. } => source.as_deref().and_then(|path| {
                let mode = match action {
                    Action::Transition { mode, .. } => *mode,
                    _ => managed.item.mode,
                };
                if matches!(mode, Mode::Backup | Mode::Sync | Mode::Archive) {
                    let excludes = Self::exclusions(&managed.item).ok()?;
                    files::source_size(path, &excludes).ok()
                } else {
                    files::logical_size(path).ok()
                }
            }),
            _ => None,
        };
        let destination = if matches!(action, Action::CompressedBackup) {
            self.compressed_folder(managed)?
        } else {
            destination
        };
        let target_exists = match action {
            Action::Restore { target } | Action::ConvertReference { target, .. } => {
                Some(fs::symlink_metadata(files::checked(target)?).is_ok())
            }
            _ => None,
        };
        Ok(
            json!({"action":action,"source":source,"destination":destination,"effects":effects,
            "estimated_bytes":estimate.map(|value| value.0), "estimated_files":estimate.map(|value| value.1),
            "target_exists":target_exists, "reference_target":reference_target}),
        )
    }

    fn run(&self, managed: &mut Managed, action: Action) -> Result<()> {
        let (source, destination) = self.paths(managed)?;
        let local = || source.as_deref().context("No local source");
        match action {
            Action::Reconcile => {
                ensure!(managed.enabled, "Item is suspended");
                if managed.awaiting_review {
                    managed.awaiting_review = false;
                    self.save(managed)?;
                }
                match managed.item.mode {
                    Mode::Backup | Mode::Archive => self.backup(managed, local()?, &destination)?,
                    Mode::Sync => self.sync(managed, local()?, &destination)?,
                    Mode::Linked => self.link(managed, local()?, &destination)?,
                    Mode::Reference => {
                        ensure!(destination.exists(), "Dropbox location is unavailable")
                    }
                }
                if let Ok((bytes, files)) = files::logical_size(&destination) {
                    self.db.execute(
                        "INSERT OR REPLACE INTO item_stats VALUES (?1,?2,?3)",
                        params![managed.item.id, bytes, files],
                    )?;
                }
                self.save_reconciliation(managed)?;
            }
            Action::UpdatePolicy { item } => {
                self.apply_policy(managed, *item)?;
            }
            Action::ExcludePath { scan, path, folder } => {
                let item = self.policy_with_exclusion(managed, scan, &path, folder.as_deref())?;
                self.apply_policy(managed, item)?;
            }
            Action::Preflight => self.preflight(managed, local()?)?,
            Action::CompressedBackup => self.compressed_backup(managed, local()?)?,
            Action::Incremental { paths } => {
                self.incremental(managed, local()?, &destination, paths)?;
                managed.last_run = now();
                self.save(managed)?;
            }
            Action::Verify => {
                let exclude = Self::exclusions(&managed.item)?;
                let remote = self.scan(&destination, &exclude)?;
                if managed.item.mode == Mode::Sync {
                    let local = self
                        .scan(local()?, &exclude)
                        .context("Could not verify the local source")?;
                    ensure!(local == remote, "Verification found differences");
                } else if let Some(source) = source
                    .as_ref()
                    .filter(|source| source.exists() && managed.item.mode != Mode::Linked)
                {
                    ensure!(
                        self.scan(source, &exclude)?
                            .iter()
                            .all(|(key, value)| remote.get(key) == Some(value)),
                        "Verification found differences"
                    );
                }
            }
            Action::Restore { target } => self.restore(&destination, &target)?,
            Action::CommitArchive { cloud_confirmed } => {
                ensure!(
                    managed.item.mode == Mode::Archive && cloud_confirmed && managed.last_run > 0,
                    "A verified archive and explicit Dropbox confirmation are required"
                );
                managed.check_archive_release_exclusions()?;
                self.release_archive(managed, local()?, &destination)?;
            }
            Action::Unlink => {
                ensure!(managed.item.mode == Mode::Linked, "Item is not linked");
                self.ensure_current_revision()?;
                self.unlink(&managed.item.id, local()?, &destination)?;
                managed.item.mode = Mode::Backup;
                managed.enabled = false;
                self.save(managed)?;
                self.export()?;
            }
            Action::ReleaseLinkedOriginal => {
                ensure!(managed.item.mode == Mode::Linked, "The item is not linked");
                let source = local()?;
                ensure!(
                    fs::read_link(source)? == destination,
                    "Local path is not the managed link"
                );
                let retained =
                    source.with_file_name(format!(".dropboxmate-original-{}", managed.item.id));
                let original = files::scan_verified(&retained, self.periodic_checkpoint())?;
                let archive = files::scan_verified(&destination, self.periodic_checkpoint())?;
                ensure!(
                    original.contents == archive.contents,
                    "The retained original differs from Dropbox. Review both versions before releasing it."
                );
                self.verify_release_inputs((&destination, &archive), Some((&retained, &original)))?;
                if retained.is_dir() {
                    fs::remove_dir_all(retained)?;
                } else {
                    fs::remove_file(retained)?;
                }
            }
            Action::Unmanage {
                remove_link,
                restore_original,
            } => {
                ensure!(
                    !(remove_link && restore_original),
                    "Choose one action for the local path"
                );
                self.ensure_current_revision()?;
                if remove_link || restore_original {
                    self.unmanage_local_path(managed, local()?, &destination, remove_link)?;
                } else {
                    self.unregister(&managed.item.id)?;
                }
            }
            Action::Transition { mode } => {
                let previous = managed.item.mode;
                let source = local()?;
                let (mut proposal, target) = self.review_transition(managed, mode, &destination)?;
                self.ensure_current_revision()?;
                if previous == Mode::Linked {
                    if mode == Mode::Archive {
                        files::check_linked_archive_destination(
                            &destination,
                            &target,
                            &Self::exclusions(&proposal.item)?,
                            self.periodic_checkpoint(),
                        )?;
                    }
                    self.unlink(&managed.item.id, source, &destination)?;
                }
                if previous == Mode::Archive && !source.exists() {
                    self.restore(&destination, source)?;
                }
                if target != destination {
                    self.baseline(&proposal.item.id, &Inventory::new())?;
                }
                match mode {
                    Mode::Linked => self.link(&proposal, source, &target)?,
                    Mode::Backup | Mode::Archive => self.backup(&proposal, source, &target)?,
                    Mode::Sync => {
                        self.baseline(&proposal.item.id, &Inventory::new())?;
                        self.sync(&proposal, source, &target)?;
                    }
                    Mode::Reference => unreachable!(),
                }
                self.save_reconciliation(&mut proposal)?;
                self.export()?;
            }
            Action::RemapReference { destination } => {
                self.ensure_current_revision()?;
                self.review_reference_remap(managed, &destination)?;
                managed.item.destination = destination;
                self.save(managed)?;
                self.export()?;
            }
            Action::ConvertReference {
                mode,
                target,
                destination: relative,
            } => {
                ensure!(
                    managed.item.mode == Mode::Reference && mode != Mode::Reference,
                    "Select a local storage policy for the Dropbox reference"
                );
                self.ensure_current_revision()?;
                managed.item.mode = mode;
                managed.item.source = Some(target.clone());
                managed.item.destination = relative;
                managed.source_override = None;
                managed.enabled = true;
                self.validate(managed)?;
                let (source, managed_destination) = self.paths(managed)?;
                let source = source.context("A local path is required")?;
                self.restore(&destination, &source)?;
                match mode {
                    Mode::Backup | Mode::Archive => {
                        self.backup(managed, &source, &managed_destination)?
                    }
                    Mode::Sync => self.sync(managed, &source, &managed_destination)?,
                    Mode::Linked => self.link(managed, &source, &managed_destination)?,
                    Mode::Reference => unreachable!(),
                }
                self.save_reconciliation(managed)?;
                self.export()?;
            }
            Action::Resolve { path, choice } => {
                self.resolve_conflict(managed, local()?, &destination, &path, &choice)?;
            }
        }
        Ok(())
    }

    /// Queue relevant watch changes, retaining structural events even inside exclusions.
    pub fn changed(&self, paths: &[PathBuf], structural_changes: &BTreeSet<PathBuf>) -> Result<()> {
        for managed in self
            .items()?
            .into_iter()
            .filter(|item| item.watches_changes() && !item.awaiting_review)
        {
            let Ok((source, destination)) = self.paths(&managed) else {
                continue;
            };
            let source = source.as_deref();
            let sync_destination =
                (managed.item.mode == Mode::Sync).then_some(destination.as_path());
            let disk_source = source.and_then(files::path_with_disk_spelling);
            let disk_destination = sync_destination.and_then(files::path_with_disk_spelling);
            // Let an item's worker report invalid saved rules without interrupting other watches.
            let exclusions = Self::exclusions(&managed.item).unwrap_or_default();
            let relevant = paths
                .iter()
                .filter(|path| {
                    let exclusions = (!structural_changes.contains(*path)).then_some(&exclusions);
                    source.is_some_and(|root| {
                        relevant_watch_change(path, root, disk_source.as_ref(), exclusions)
                    }) || sync_destination.is_some_and(|root| {
                        relevant_watch_change(path, root, disk_destination.as_ref(), exclusions)
                    })
                })
                .collect::<Vec<_>>();
            if relevant.is_empty() || self.skip_absent_archive(&managed, source)? {
                continue;
            }
            let source = disk_source
                .as_ref()
                .map(|(path, _)| path.as_path())
                .or(source);
            let destination = disk_destination
                .as_ref()
                .map(|(path, _)| path.as_path())
                .or(sync_destination);
            if let (Some(source), Some(destination)) = (source, destination)
                && self
                    .sync_events_already_reconciled(
                        &managed.item.id,
                        source,
                        destination,
                        &relevant,
                    )
                    .unwrap_or(false)
            {
                continue;
            }
            let delta = source.filter(|source| source.is_dir()).and_then(|source| {
                relevant
                    .iter()
                    .map(|path| {
                        path.strip_prefix(source)
                            .ok()
                            .filter(|relative| {
                                // A reported rename to an excluded name can hide a managed deletion.
                                let ambiguous_rename = structural_changes.contains(*path)
                                    && files::excluded_path(relative, &exclusions);
                                !relative.as_os_str().is_empty()
                                    && !ambiguous_rename
                                    && path.is_file()
                            })
                            .map(Path::to_path_buf)
                    })
                    .collect::<Option<Vec<_>>>()
            });
            let action = match delta {
                Some(paths)
                    if managed.item.mode == Mode::Backup
                        && paths.len() <= 128
                        && !self.inventory(&managed.item.id)?.is_empty() =>
                {
                    Action::Incremental { paths }
                }
                _ => Action::Reconcile,
            };
            self.queue_watch(&managed.item.id, action)?;
        }
        Ok(())
    }

    /// Skip events only while both copies still match a recently verified sync.
    fn sync_events_already_reconciled(
        &self,
        id: &str,
        source: &Path,
        destination: &Path,
        paths: &[&PathBuf],
    ) -> Result<bool> {
        if paths.len() > MAX_SYNC_ECHO_FILES * 2 {
            return Ok(false);
        }
        let observed = self.sync_echoes.lock().ok().and_then(|echoes| {
            echoes
                .get(id)
                .filter(|entry| entry.recorded.elapsed() < SYNC_ECHO_TTL)
                .map(|entry| entry.files.clone())
        });
        let Some(observed) = observed else {
            return Ok(false);
        };
        let pending: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE item=?1 AND state IN
             ('queued','running','paused','cancelling','recovery_required'))",
            [id],
            |row| row.get(0),
        )?;
        if pending {
            return Ok(false);
        }
        let relative = paths
            .iter()
            .map(|path| {
                path.strip_prefix(source)
                    .or_else(|_| path.strip_prefix(destination))
            })
            .collect::<Result<BTreeSet<_>, _>>()?;
        Ok(relative.into_iter().all(|key| {
            observed.get(key).is_some_and(|(local, remote)| {
                files::matches_fingerprint(&Self::entry(source, key), local)
                    && files::matches_fingerprint(&Self::entry(destination, key), remote)
            })
        }))
    }

    /// Return the configured Dropbox root for monitoring changes to its directory entry.
    pub fn configured_dropbox(&self) -> Result<Option<PathBuf>> {
        Ok(self.get::<Environment>("environment")?.map(|env| env.dropbox))
    }

    /// Return each continuous item's watch roots, with unavailable paths marked by item.
    pub fn watch_roots(&self) -> Result<BTreeMap<String, Option<ItemWatchPaths>>> {
        let mut monitored = self
            .items()?
            .into_iter()
            .filter(Managed::watches_changes)
            .peekable();
        if monitored.peek().is_some() {
            self.root()?;
        }
        Ok(monitored
            .map(|managed| {
                let roots = self
                    .paths(&managed)
                    .ok()
                    .map(|(source, destination)| ItemWatchPaths {
                        source,
                        sync_destination: (managed.item.mode == Mode::Sync).then_some(destination),
                    });
                (managed.item.id, roots)
            })
            .collect())
    }

    fn queue_watch(&self, id: &str, action: Action) -> Result<()> {
        let pending: Option<(i64, String)> = self
            .db
            .query_row(
                "SELECT id,action FROM jobs WHERE item=?1 AND state='queued'
            AND NOT EXISTS(SELECT 1 FROM unmanage_path WHERE item=?1)
            AND json_extract(action,'$.kind') IN ('reconcile','incremental') ORDER BY id LIMIT 1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((job, existing)) = pending {
            let existing = serde_json::from_str::<Action>(&existing)?;
            let next = match (existing, action) {
                (Action::Incremental { paths: before }, Action::Incremental { paths: after }) => {
                    Action::Incremental {
                        paths: before
                            .into_iter()
                            .chain(after)
                            .collect::<BTreeSet<_>>()
                            .into_iter()
                            .collect(),
                    }
                }
                _ => Action::Reconcile,
            };
            let next = match next {
                Action::Incremental { ref paths } if paths.len() > 128 => Action::Reconcile,
                next => next,
            };
            self.db.execute(
                "UPDATE jobs SET action=?2 WHERE id=?1",
                params![job, serde_json::to_string(&next)?],
            )?;
        } else {
            self.db.execute(
                "INSERT INTO jobs(item,action,state,queued) SELECT ?1,?2,'queued',?3
                WHERE EXISTS(SELECT 1 FROM items WHERE id=?1)
                AND NOT EXISTS(SELECT 1 FROM unmanage_path WHERE item=?1)
                AND NOT EXISTS(SELECT 1 FROM jobs WHERE item=?1 AND state='recovery_required')",
                params![id, serde_json::to_string(&action)?, now()],
            )?;
        }
        Ok(())
    }

    /// Leave the intentionally released original alone until the user restores a local source.
    fn skip_absent_archive(&self, managed: &Managed, source: Option<&Path>) -> Result<bool> {
        if !managed.missing_archive_original(source) {
            return Ok(false);
        }
        if managed.confirmed_archive(self.archive_status(&managed.item.id)?) {
            return Ok(true);
        }
        // The watcher can see the original move while a release is still verifying its staged copy.
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE item=?1 AND state IN ('running','paused','cancelling')
             AND json_extract(action,'$.kind')='commit_archive')",
            [&managed.item.id],
            |row| row.get(0),
        )?)
    }

    fn auto_queue(&self, managed: &Managed) -> Result<()> {
        if managed.item.mode == Mode::Archive
            && let Ok((source, _)) = self.paths(managed)
            && self.skip_absent_archive(managed, source.as_deref())?
        {
            return Ok(());
        }
        let action = serde_json::to_string(&Action::Reconcile)?;
        self.db.execute("INSERT INTO jobs(item,action,state,queued)
            SELECT ?1,?2,'queued',?3 WHERE EXISTS(SELECT 1 FROM items WHERE id=?1)
            AND NOT EXISTS(SELECT 1 FROM unmanage_path WHERE item=?1) AND NOT EXISTS
            (SELECT 1 FROM jobs WHERE item=?1 AND state IN ('queued','running','paused','cancelling','recovery_required'))",
            params![managed.item.id,action,now()])?;
        Ok(())
    }

    /// Decide whether a quiet continuous backup needs a reconciliation to expire retained files.
    fn retention_due(&self, item: &Item) -> Result<bool> {
        let observed: Option<u64> = self.db.query_row(
            "SELECT MIN(observed) FROM retained_deletions WHERE item=?1",
            [&item.id],
            |row| row.get(0),
        )?;
        let Some(observed) = observed else {
            return Ok(false);
        };
        let due = observed.saturating_add(item.retention_seconds.unwrap_or(DEFAULT_RETENTION_SECONDS));
        let current = now();
        if current < due {
            return Ok(false);
        }
        // Avoid a full tree scan every scheduler tick when a source stays unavailable.
        let recent_failure: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE item=?1 AND state IN ('failed','cancelled')
             AND json_extract(action,'$.kind')='reconcile' AND COALESCE(finished,queued)>=?2)",
            params![item.id, due.max(current.saturating_sub(RETENTION_RETRY_SECONDS))],
            |row| row.get(0),
        )?;
        Ok(!recent_failure)
    }

    /// Queue startup, interval and continuous retention jobs at their appropriate times.
    pub fn schedule(&self, started: u64, startup: bool) -> Result<()> {
        for managed in self.items()?.into_iter().filter(Managed::runs_automatically) {
            match managed.item.schedule {
                Schedule::Startup | Schedule::Continuous if startup => self.auto_queue(&managed)?,
                Schedule::Continuous
                    if managed.item.mode == Mode::Backup
                        && matches!(managed.item.deletion, Deletion::Retain)
                        && self.retention_due(&managed.item)? =>
                {
                    self.auto_queue(&managed)?;
                }
                Schedule::Interval { seconds, catch_up } => {
                    let floor = if catch_up { 0 } else { started };
                    let last: u64 = self.db.query_row(
                        "SELECT COALESCE(MAX(queued),0) FROM jobs WHERE item=?1
                         AND json_valid(action) AND json_extract(action,'$.kind') IN ('reconcile','incremental')",
                        [&managed.item.id],
                        |row| row.get(0),
                    )?;
                    if now().saturating_sub(last.max(floor)) >= seconds {
                        self.auto_queue(&managed)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Reserve the next queued job before handing it to the worker.
    pub fn claim(&self) -> Result<Option<Work>> {
        if self.get::<bool>("paused")?.unwrap_or(false) || self.battery_pause()? {
            return Ok(None);
        }
        let job: Option<Work> = self
            .db
            .query_row(
                "SELECT candidate.id,candidate.item,candidate.action FROM jobs AS candidate
                 LEFT JOIN unmanage_path AS held ON held.item=candidate.item
                 WHERE candidate.state='queued'
                 AND (held.job IS NULL OR held.job=candidate.id)
                 AND NOT EXISTS (
                    SELECT 1 FROM jobs AS active WHERE active.state IN ('running','paused','cancelling')
                    AND (active.item=candidate.item
                      OR (json_extract(active.action,'$.kind') IN ('update_policy','exclude_path')
                          AND json_extract(candidate.action,'$.kind') IN ('update_policy','exclude_path'))
                      OR json_extract(active.action,'$.kind') NOT IN ('reconcile','incremental','verify','update_policy','exclude_path')
                      OR EXISTS(SELECT 1 FROM items WHERE id IN (active.item,candidate.item)
                                AND json_extract(data,'$.item.mode')='linked')
                      OR json_extract(candidate.action,'$.kind') NOT IN ('reconcile','incremental','verify','update_policy','exclude_path')))
                 AND (held.job IS NOT NULL OR NOT EXISTS (
                    SELECT 1 FROM jobs AS pending WHERE pending.state='queued' AND pending.item=candidate.item
                    AND pending.id<candidate.id
                    AND json_extract(pending.action,'$.kind') IN ('update_policy','exclude_path')))
                 ORDER BY candidate.id LIMIT 1",
                [],
                |row| {
                    Ok(Work {
                        id: row.get(0)?,
                        item: row.get(1)?,
                        action: row.get(2)?,
                    })
                },
            )
            .optional()?;
        if let Some(job) = &job {
            self.db.execute(
                "UPDATE jobs SET state='running',started=?2,attempts=attempts+1 WHERE id=?1",
                params![job.id, now()],
            )?;
        }
        Ok(job)
    }

    /// Execute a claimed job and persist the result.
    pub fn execute(&self, job: Work) -> Result<()> {
        if let Ok(mut echoes) = self.sync_echoes.lock() {
            echoes.remove(&job.item);
        }
        self.active.set(Some(job.id));
        let result = self
            .checkpoint()
            .and_then(|()| {
                self.db
                    .execute("DELETE FROM job_results WHERE job=?1", [job.id])?;
                self.item(&job.item)
            })
            .and_then(|mut item| self.run(&mut item, serde_json::from_str(&job.action)?));
        self.active.set(None);
        let cancelled: bool = self.db.query_row(
            "SELECT state='cancelling' FROM jobs WHERE id=?1",
            [job.id],
            |row| row.get(0),
        )?;
        let (state, error) = match result {
            Err(_) if cancelled => ("cancelled", None),
            Ok(()) => ("completed", None),
            Err(error) => ("failed", Some(format!("{error:#}"))),
        };
        self.db.execute(
            "UPDATE jobs SET state=?2,finished=?3,error=?4 WHERE id=?1",
            params![job.id, state, now(), error],
        )?;
        Ok(())
    }

    /// Remove only operational registration and keep user content in place.
    fn unregister(&self, id: &str) -> Result<Value> {
        let transaction = self.db.unchecked_transaction()?;
        ensure!(
            transaction.execute("DELETE FROM items WHERE id=?1", [id])? == 1,
            "The item is no longer registered."
        );
        self.export()?;
        transaction.execute(
            "UPDATE jobs SET state='cancelled' WHERE item=?1 AND state='queued'",
            [id],
        )?;
        for table in [
            "baseline",
            "conflicts",
            "unmanage_path",
            "item_stats",
            "archive_state",
            "archive_release",
            "retained_deletions",
        ] {
            transaction.execute(&format!("DELETE FROM {table} WHERE item=?1"), [id])?;
        }
        transaction.commit()?;
        Ok(Value::Null)
    }

    /// Build an edited policy while retaining the item's operational state.
    fn revised_policy(&self, before: &Managed, item: Item) -> Result<Managed> {
        ensure!(
            before.item.id == item.id
                && before.item.source == item.source
                && before.item.destination == item.destination
                && before.item.mode == item.mode,
            "Review a storage transition before changing paths or mode"
        );
        let after = Managed {
            item,
            enabled: before.enabled,
            awaiting_review: before.awaiting_review,
            source_override: before.source_override.clone(),
            last_run: before.last_run,
        };
        self.validate(&after)?;
        Ok(after)
    }

    /// Publish an item edit from the service or from the policy worker.
    fn apply_policy(&self, before: &Managed, item: Item) -> Result<Value> {
        let after = self.revised_policy(before, item)?;
        self.save(&after)?;
        if let Err(error) = self.export() {
            self.save(before)?;
            return Err(error);
        }
        Ok(json!(after))
    }

    /// Exclude a reviewed entry or one of its enclosing folders.
    fn policy_with_exclusion(
        &self,
        managed: &Managed,
        scan: i64,
        path: &str,
        folder: Option<&str>,
    ) -> Result<Item> {
        let entry = Path::new(path);
        files::relative(entry)?;
        if let Some(folder) = folder {
            let parent = Path::new(folder);
            files::relative(parent)?;
            ensure!(
                entry != parent && entry.starts_with(parent),
                "Choose an enclosing folder of the reviewed entry"
            );
        }
        let raw: String = self.db.query_row(
            "SELECT data FROM job_results JOIN jobs ON jobs.id=job_results.job
             WHERE jobs.id=?1 AND jobs.item=?2 AND jobs.state='completed'
             AND json_extract(jobs.action,'$.kind')='preflight'",
            params![scan, managed.item.id],
            |row| row.get(0),
        )?;
        let result: Value = serde_json::from_str(&raw)?;
        ensure!(
            result["source"] == json!(self.paths(managed)?.0)
                && result["issues"].as_array().is_some_and(|issues| issues
                    .iter()
                    .any(|issue| issue["path"] == path && issue["excludable"] == true)),
            "Run a new source check before excluding this entry"
        );
        let mut item = managed.item.clone();
        let rule = globset::escape(&folder.unwrap_or(path).replace('\\', "\\\\"));
        if !item.exclusions.contains(&rule) {
            item.exclusions.push(rule);
        }
        Ok(item)
    }

    /// Keep immediate saves for idle items and defer edits behind conflicting work.
    fn submit_policy(&self, before: &Managed, item: Item, action: Action) -> Result<Value> {
        let id = &before.item.id;
        let busy: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE
                (item=?1 AND state IN ('queued','running','paused','cancelling'))
                 OR (state IN ('running','paused','cancelling') AND json_extract(action,'$.kind')
                     IN ('unlink','unmanage','transition','convert_reference','remap_reference','update_policy','exclude_path')))",
            [id],
            |row| row.get(0),
        )?;
        if busy {
            self.revised_policy(before, item)?;
            let job = self.enqueue(id, &action)?;
            return Ok(json!({"queued":true,"job":job}));
        }
        self.apply_policy(before, item)
    }

    /// Persist a job and return the identifier shown in Activity.
    fn enqueue(&self, id: &str, action: &Action) -> Result<i64> {
        self.db.execute(
            "INSERT INTO jobs(item,action,state,queued) VALUES (?1,?2,'queued',?3)",
            params![id, serde_json::to_string(action)?, now()],
        )?;
        Ok(self.db.last_insert_rowid())
    }

    /// Protect in-flight item snapshots and serialize operations that publish configuration.
    fn check_configuration_edit(&self, request: &Request) -> Result<()> {
        let (item, replaces_configuration) = match request {
            Request::Configure { .. } | Request::Import | Request::RecoverConfiguration { .. } => {
                (None, true)
            }
            Request::Enable { id, .. } | Request::Remove { id } => (Some(id.as_str()), false),
            Request::Add { .. } | Request::Export => (None, false),
            _ => return Ok(()),
        };
        let (item_busy, configuration_busy): (bool, bool) = self.db.query_row(
            "SELECT
                COALESCE(MAX(CASE WHEN item=?1 THEN 1 ELSE 0 END), 0),
                COALESCE(MAX(CASE WHEN ?2 OR json_extract(action,'$.kind') IN
                    ('unlink','unmanage','transition','convert_reference','remap_reference','update_policy','exclude_path')
                    THEN 1 ELSE 0 END), 0)
             FROM jobs WHERE state IN ('running','paused','cancelling')",
            params![item, replaces_configuration],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        ensure!(
            !item_busy,
            "Wait for this item's current operation to finish before editing it."
        );
        ensure!(
            !configuration_busy,
            "Wait for the current operation to finish before changing shared configuration."
        );
        Ok(())
    }

    /// Direct new work to the existing Retry once Unmanage has changed the local path.
    fn check_pending_unmanage(&self, request: &Request) -> Result<()> {
        let id = match request {
            Request::Enable { id, .. }
            | Request::Remove { id }
            | Request::Plan { id, .. }
            | Request::Queue { id, .. }
            | Request::ExcludePath { id, .. } => id,
            Request::UpdateItem { item } => &item.id,
            _ => return Ok(()),
        };
        let pending: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM unmanage_path WHERE item=?1)",
            [id],
            |row| row.get(0),
        )?;
        ensure!(
            !pending,
            "Retry Unmanage in Activity before starting a new operation on this item."
        );
        Ok(())
    }

    /// Handle a service operation without performing long-running transfers.
    pub fn request(&mut self, request: Request) -> Result<Value> {
        self.check_pending_unmanage(&request)?;
        self.check_configuration_edit(&request)?;
        match request {
            Request::ScanCleanup { include_excluded } => self.scan_cleanup(include_excluded),
            Request::PlanCleanup => self.plan_cleanup(),
            Request::CleanupPreview {
                token,
                category,
                after,
                query,
            } => self.cleanup_preview(&token, &category, after, &query),
            Request::CleanupBatch { token, categories, after } => self.cleanup_batch(&token, &categories, after),
            Request::CompactDatabase => self.compact_database(),
            Request::ReviewCleanupVersion { path, identity } => self.review_cleanup_version(&path, &identity),
            Request::RecoveryFolder { id } => self.existing_recovery_folder(&id),
            Request::Status => {
                let env = self.get::<Environment>("environment")?;
                let dropbox_folder = env
                    .as_ref()
                    .and_then(|environment| environment.available_dropbox_root().ok());
                let dropbox_free_bytes = dropbox_folder
                    .as_deref()
                    .and_then(|path| files::volume_free_bytes(path).ok());
                let manifest = env
                    .as_ref()
                    .and_then(|_| self.read_manifest().ok().flatten());
                let portable = self.get::<String>("revision")?;
                let divergent = manifest
                    .as_ref()
                    .and_then(|head| self.divergent_revisions(head).ok())
                    .unwrap_or_default();
                Ok(
                    json!({"version":env!("CARGO_PKG_VERSION"),"protocol_version":1,"first_run_review":true,
                    "device":self.device,"environment":env,
                    "discovered":crate::storage::Provider::Dropbox.discover(),"free_bytes":files::free_bytes(&self.state).ok(),"paused":self.get::<bool>("paused")?.unwrap_or(false),
                    "portable_configuration":manifest.is_some(), "recovery_folders":true,
                    "dropbox_available":env.as_ref().map(|_| dropbox_folder.is_some()),
                    "dropbox_free_bytes":dropbox_free_bytes,
                    "preferences":self.preferences()?, "battery_paused":self.battery_pause()?,
                    "configuration_changed":!divergent.is_empty() || manifest.as_ref().map(|value| &value.revision) != portable.as_ref(),
                    "divergent_revisions":divergent,
                    "portable_revision":portable,
                    "dashboard_snapshot":true}),
                )
            }
            Request::Preferences { value } => {
                ensure!(
                    (1..=4).contains(&value.concurrent_jobs),
                    "Select between one and four concurrent jobs"
                );
                ensure!(
                    matches!(value.appearance.as_str(), "system" | "light" | "dark"),
                    "Unsupported appearance"
                );
                self.set("preferences", &value)?;
                Ok(json!(value))
            }
            Request::List => self.listing(),
            Request::Jobs => {
                // Retry refreshes queued. Keep older pending and Unmanage recovery operations as well.
                let mut statement = self.db.prepare("WITH recent_jobs AS (
                        SELECT id FROM jobs ORDER BY queued DESC,id DESC LIMIT 250
                    )
                    SELECT jobs.id,item,action,state,queued,started,finished,error,attempts,total,files,progress.bytes,current,
                           transfer_estimates.bytes,job_results.data
                    FROM jobs LEFT JOIN progress ON progress.job=jobs.id
                    LEFT JOIN job_results ON job_results.job=jobs.id
                    LEFT JOIN transfer_estimates ON transfer_estimates.job=jobs.id
                    WHERE jobs.id IN (
                        SELECT id FROM recent_jobs
                        UNION ALL
                        SELECT id FROM jobs
                        WHERE state IN ('queued','running','paused','cancelling','recovery_required')
                        UNION ALL
                        SELECT job FROM unmanage_path
                    )
                    ORDER BY jobs.id DESC")?;
                let rows = statement.query_map([], |row| {
                    let action: String = row.get(2)?;
                    Ok(json!({"id":row.get::<_,i64>(0)?,"item":row.get::<_,String>(1)?,
                        "action":serde_json::from_str::<Value>(&action).unwrap_or_default(),
                        "state":row.get::<_,String>(3)?,"queued":row.get::<_,u64>(4)?,
                        "started":row.get::<_,Option<u64>>(5)?,"finished":row.get::<_,Option<u64>>(6)?,
                        "error":row.get::<_,Option<String>>(7)?,"attempts":row.get::<_,u64>(8)?,
                        "total_files":row.get::<_,Option<u64>>(9)?,"processed_files":row.get::<_,Option<u64>>(10)?,
                        "processed_bytes":row.get::<_,Option<u64>>(11)?,"current":row.get::<_,Option<String>>(12)?,
                        "total_bytes":row.get::<_,Option<u64>>(13)?,
                        "result":row.get::<_,Option<String>>(14)?.and_then(|raw| serde_json::from_str::<Value>(&raw).ok())}))
                })?.collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(json!(rows))
            }
            Request::Dashboard { selected } => {
                let status = self.request(Request::Status)?;
                let items = self.listing()?;
                let jobs = self.request(Request::Jobs)?;
                let conflicts = selected.map_or_else(
                    || Some(json!([])),
                    |id| self.request(Request::Conflicts { id }).ok(),
                );
                Ok(json!({"status":status, "items":items, "jobs":jobs, "conflicts":conflicts}))
            }
            Request::JobDetails { job } => {
                let mut statement = self
                    .db
                    .prepare("SELECT path,bytes FROM job_files WHERE job=?1 ORDER BY entry")?;
                let rows = statement
                    .query_map([job], |row| {
                        Ok(json!({"path":row.get::<_,String>(0)?,"bytes":row.get::<_,u64>(1)?}))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(json!(rows))
            }
            Request::UpdateItem { item } => {
                let before = self.item(&item.id)?;
                let action = Action::UpdatePolicy {
                    item: Box::new(item.clone()),
                };
                self.submit_policy(&before, item, action)
            }
            Request::ExcludePath {
                id,
                scan,
                path,
                folder,
            } => {
                let before = self.item(&id)?;
                let item = self.policy_with_exclusion(&before, scan, &path, folder.as_deref())?;
                self.submit_policy(&before, item, Action::ExcludePath { scan, path, folder })
            }
            Request::Conflicts { id } => {
                let mut statement = self
                    .db
                    .prepare("SELECT path,data FROM conflicts WHERE item=?1 ORDER BY path")?;
                let rows = statement
                    .query_map([id], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .map(|row| -> Result<Value> {
                        let (path, data) = row?;
                        Ok(json!({"path":path,"versions":serde_json::from_str::<Conflict>(&data)?}))
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(json!(rows))
            }
            Request::Configure { dropbox, namespace } => {
                files::relative(&namespace)?;
                let provider = crate::storage::Provider::Dropbox;
                let dropbox = provider.validate_root(&dropbox)?;
                ensure!(
                    dropbox.is_dir()
                        && dropbox.parent().is_some()
                        && !storage_paths_overlap(&dropbox, &self.state),
                    "Choose an existing Dropbox directory outside local operational state"
                );
                files::checked(&dropbox.join(&namespace))?;
                ensure!(
                    self.items()?.is_empty(),
                    "Remove existing item registrations before changing the root"
                );
                let requires_mount =
                    files::is_mount_boundary(&dropbox, &fs::symlink_metadata(&dropbox)?)?;
                self.set(
                    "environment",
                    &Environment {
                        dropbox,
                        namespace,
                        provider,
                        requires_mount,
                    },
                )?;
                self.db
                    .execute("DELETE FROM settings WHERE key='revision'", [])?;
                self.request(Request::Status)
            }
            Request::Add { mut item, review_first } => {
                ensure!(self.item(&item.id).is_err(), "Item already exists");
                if let (Some(source), Some(home)) = (item.source.as_mut(), std::env::var_os("HOME"))
                {
                    if let Ok(rest) = source.strip_prefix(home) {
                        *source = Path::new("$HOME").join(rest);
                    }
                }
                let managed = Managed {
                    item,
                    enabled: true,
                    awaiting_review: review_first == Some(true),
                    source_override: None,
                    last_run: 0,
                };
                self.validate(&managed)?;
                let tx = self.db.unchecked_transaction()?;
                self.save(&managed)?;
                if managed.watches_changes() && review_first == Some(false) {
                    self.queue_watch(&managed.item.id, Action::Reconcile)?;
                }
                self.export()?;
                tx.commit()?;
                Ok(json!(managed))
            }
            Request::Enable {
                id,
                enabled,
                source_override,
            } => {
                let mut managed = self.item(&id)?;
                let activated = enabled && !managed.enabled;
                managed.enabled = enabled;
                if source_override.is_some() {
                    managed.source_override = source_override;
                }
                self.validate(&managed)?;
                let tx = self.db.unchecked_transaction()?;
                self.save(&managed)?;
                if activated && managed.watches_changes() && !managed.awaiting_review {
                    let source = if managed.item.mode == Mode::Archive {
                        self.paths(&managed)?.0
                    } else {
                        None
                    };
                    if !self.skip_absent_archive(&managed, source.as_deref())? {
                        self.queue_watch(&id, Action::Reconcile)?;
                    }
                }
                self.write_device()?;
                tx.commit()?;
                Ok(json!(managed))
            }
            Request::Remove { id } => self.unregister(&id),
            Request::Plan { id, action } => self.plan(&self.item(&id)?, &action),
            Request::Queue { id, action, first_run_confirmed } => {
                let item = self.item(&id)?;
                if matches!(action, Action::Reconcile | Action::CompressedBackup) {
                    ensure!(item.enabled, "Item is suspended");
                }
                if matches!(action, Action::Reconcile) {
                    ensure!(
                        !item.awaiting_review || first_run_confirmed,
                        "Review and confirm this item's first run in DropBoxMate using Run Now."
                    );
                }
                Ok(json!(self.enqueue(&id, &action)?))
            }
            Request::Pause { paused } => {
                self.set("paused", &paused)?;
                Ok(json!(paused))
            }
            Request::Cancel { job } => {
                ensure!(self.db.execute("UPDATE jobs SET state=CASE WHEN state='queued' THEN 'cancelled' ELSE 'cancelling' END,
                    finished=CASE WHEN state='queued' THEN ?2 ELSE finished END
                    WHERE id=?1 AND state IN ('queued','running','paused')", params![job,now()])? == 1,
                    "Only queued or active jobs can be cancelled");
                Ok(Value::Null)
            }
            Request::Retry { job } => {
                let transaction = self.db.transaction()?;
                ensure!(
                    transaction.execute(
                        "UPDATE jobs SET state='queued',queued=?2,started=NULL,finished=NULL,error=NULL
                         WHERE id=?1 AND state IN ('failed','recovery_required','cancelled')",
                        params![job, now()],
                    )? == 1,
                    "This job cannot be retried"
                );
                for query in [
                    "DELETE FROM progress WHERE job=?1",
                    "DELETE FROM job_files WHERE job=?1",
                    "DELETE FROM job_results WHERE job=?1",
                    "DELETE FROM transfer_estimates WHERE job=?1",
                ] {
                    transaction.execute(query, [job])?;
                }
                transaction.commit()?;
                Ok(Value::Null)
            }
            Request::Export => self.export(),
            Request::Import => self.import(),
            Request::InspectConfiguration { file, revision } => {
                let history = if let Some(revision) = revision {
                    ensure!(file.is_none(), "Choose a file or a Dropbox revision");
                    Uuid::parse_str(&revision)?;
                    Some(
                        self.root()?
                            .join(".dropboxmate/history")
                            .join(format!("{revision}.json")),
                    )
                } else {
                    file
                };
                Ok(json!(self.portable(history.as_deref())?))
            }
            Request::ExportConfiguration { file } => {
                let file = files::checked(&file)?;
                ensure!(
                    !file.exists()
                        && !storage_paths_overlap(&file, &self.state)
                        && !storage_paths_overlap(&file, &self.root()?),
                    "Choose a new configuration file outside the operational and managed directories"
                );
                let snapshot = self.snapshot(self.read_manifest()?.as_ref())?;
                files::json_new(&file, &snapshot)?;
                Ok(json!(file))
            }
            Request::RecoverConfiguration {
                file,
                revision,
                keep_local,
            } => self.recover_configuration(file.as_deref(), &revision, keep_local),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Report the Dropbox volume only while its configured folder remains available.
    #[test]
    fn status_reports_available_dropbox_volume_space() -> Result<()> {
        let fixture =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let mut engine = Engine::open(&fixture.join("state"))?;
        let result = (|| {
            let status = engine.request(Request::Status)?;
            assert_eq!(status.get("dropbox_free_bytes"), Some(&Value::Null));
            assert!(status["free_bytes"].is_u64());

            let dropbox = fixture.join("dropbox");
            fs::create_dir(&dropbox)?;
            engine.set(
                "environment",
                &json!({"dropbox":dropbox, "namespace":"DropBoxMate"}),
            )?;
            let legacy = engine.request(Request::Status)?;
            assert!(legacy["dropbox_free_bytes"].is_u64());

            let status = engine.request(Request::Configure {
                dropbox: dropbox.clone(),
                namespace: "DropBoxMate".into(),
            })?;
            assert!(status["dropbox_free_bytes"].is_u64());
            let dashboard = engine.request(Request::Dashboard { selected: None })?;
            assert!(dashboard["status"]["dropbox_free_bytes"].is_u64());

            let mut mounted_environment = engine.environment()?;
            mounted_environment.requires_mount = true;
            engine.set("environment", &mounted_environment)?;
            let status = engine.request(Request::Status)?;
            assert_eq!(status["dropbox_available"], false);
            assert_eq!(status["dropbox_free_bytes"], Value::Null);
            assert!(engine.root().is_err());
            assert!(!dropbox.join("DropBoxMate").exists());
            mounted_environment.requires_mount = false;
            engine.set("environment", &mounted_environment)?;

            let detached = fixture.join("detached");
            fs::rename(&dropbox, &detached)?;
            let status = engine.request(Request::Status)?;
            assert_eq!(status.get("dropbox_free_bytes"), Some(&Value::Null));
            assert!(status["free_bytes"].is_u64());

            symlink(&detached, &dropbox)?;
            let status = engine.request(Request::Status)?;
            assert_eq!(status.get("dropbox_free_bytes"), Some(&Value::Null));
            assert_eq!(status["dropbox_available"], false);
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Respect aliases of existing directories and retain safe fallbacks for other paths.
    #[test]
    fn storage_overlap_uses_disk_spelling() -> Result<()> {
        let fixture = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let original = fixture.join("Café");
        fs::create_dir_all(original.join("Nested"))?;
        let result = (|| {
            let alternate = fixture.join("Cafe\u{301}");
            if alternate.is_dir() {
                assert!(storage_paths_overlap(&original, &alternate.join("Nested")));
                assert!(storage_paths_overlap(&original, &alternate.join("Future")));
            }
            assert!(storage_paths_overlap(
                &fixture.join("Missing"),
                &fixture.join("missing/future")
            ));
            let link = fixture.join("ProjectLink");
            symlink(&original, &link)?;
            assert!(!storage_paths_overlap(&link, &original));
            Ok(())
        })();
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Estimate eligible backup and sync source files while restoring the full managed copy.
    #[test]
    fn storage_review_estimates_match_the_requested_copy() -> Result<()> {
        let fixture =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let engine = Engine::open(&fixture.join("state"))?;
        let result = (|| {
            let dropbox = fixture.join("dropbox");
            let destination = dropbox.join("namespace/Managed/backup");
            let source = fixture.join("source");
            fs::create_dir_all(source.join("blocked"))?;
            fs::create_dir_all(destination.join("blocked"))?;
            fs::write(source.join("included"), b"abc")?;
            fs::write(source.join("blocked/excluded"), b"excluded")?;
            fs::write(destination.join("included"), b"abcd")?;
            fs::write(destination.join("blocked/previous"), b"retained")?;
            engine.set(
                "environment",
                &Environment {
                    dropbox,
                    namespace: PathBuf::from("namespace"),
                    provider: Default::default(),
                    requires_mount: false,
                },
            )?;
            let managed = Managed {
                item: serde_json::from_value(json!({
                    "id":Uuid::new_v4(), "name":"Backup", "source":source, "destination":"backup",
                    "mode":"backup", "exclusions":["blocked"]
                }))?,
                enabled: true,
                awaiting_review: false,
                source_override: None,
                last_run: 0,
            };
            for action in [Action::Reconcile, Action::Transition { mode: Mode::Sync }] {
                let plan = engine.plan(&managed, &action)?;
                assert_eq!(plan["estimated_bytes"], 3);
                assert_eq!(plan["estimated_files"], 1);
            }
            let plan = engine.plan(
                &managed,
                &Action::Restore {
                    target: fixture.join("new"),
                },
            )?;
            assert_eq!(plan["estimated_bytes"], 12);
            assert_eq!(plan["estimated_files"], 2);
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Cancel after staging all restored files, then publish only on an explicit retry.
    #[test]
    fn cancelled_restore_does_not_publish_stage() -> Result<()> {
        let fixture =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let mut engine = Engine::open(&fixture.join("state"))?;
        let result = (|| {
            let dropbox = fixture.join("dropbox");
            let source = dropbox.join("source");
            let relative = Path::new("nested/content.txt");
            let target = fixture.join("restored");
            fs::create_dir_all(source.join("nested"))?;
            fs::write(source.join(relative), b"managed content")?;
            engine.set(
                "environment",
                &Environment {
                    dropbox,
                    namespace: PathBuf::from("namespace"),
                    provider: Default::default(),
                    requires_mount: false,
                },
            )?;
            engine.save(&Managed {
                item: serde_json::from_value(json!({
                    "id":"reference", "name":"Reference", "destination":"source", "mode":"reference"
                }))?,
                enabled: true,
                awaiting_review: false,
                source_override: None,
                last_run: 0,
            })?;
            let job = engine.enqueue("reference", &Action::Restore { target: target.clone() })?;
            engine.db.execute_batch(
                "CREATE TEMP TRIGGER cancel_staged_restore AFTER INSERT ON progress
                 WHEN NEW.files = NEW.total BEGIN
                    UPDATE jobs SET state='cancelling' WHERE id=NEW.job;
                 END;",
            )?;
            engine.execute(engine.claim()?.context("Expected restore job")?)?;
            let jobs = engine.request(Request::Jobs)?;
            ensure!(jobs[0]["state"] == "cancelled", "Restore completed after cancellation");
            assert!(!target.exists());
            assert!(!fs::read_dir(&fixture)?.any(|entry| {
                entry.is_ok_and(|entry| entry.file_name().to_string_lossy().starts_with(".dropboxmate-"))
            }));
            assert_eq!(fs::read(source.join(relative))?, b"managed content");

            engine.db.execute_batch("DROP TRIGGER cancel_staged_restore")?;
            engine.request(Request::Retry { job })?;
            engine.execute(engine.claim()?.context("Expected restore retry")?)?;
            assert_eq!(engine.request(Request::Jobs)?[0]["state"], "completed");
            assert_eq!(fs::read(target.join(relative))?, b"managed content");
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Refuse a verified deletion when the job is cancelled or the copy changed.
    #[test]
    fn verified_deletion_preserves_cancelled_or_changed_files() -> Result<()> {
        let fixture =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let engine = Engine::open(&fixture.join("state"))?;
        let result = (|| {
            let target = fixture.join("managed");
            fs::write(&target, b"only copy")?;
            let digest = files::hash(&target)?;
            let job = engine.enqueue("mirror", &Action::Reconcile)?;
            engine
                .db
                .execute("UPDATE jobs SET state='cancelling' WHERE id=?1", [job])?;
            engine.active.set(Some(job));
            let cancelled = engine.remove_verified_file(&target, &digest, "Copy changed");
            assert!(cancelled.unwrap_err().to_string().contains("Cancelled"));
            assert_eq!(fs::read(&target)?, b"only copy");

            engine.active.set(None);
            fs::write(&target, b"changed copy")?;
            let changed = engine.remove_verified_file(&target, &digest, "Copy changed");
            assert_eq!(changed.unwrap_err().to_string(), "Copy changed");
            assert_eq!(fs::read(&target)?, b"changed copy");
            let verified = files::hash(&target)?;
            engine.remove_verified_file(&target, &verified, "Copy changed")?;
            assert!(!target.exists());
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Stop a cancelled archive verification without staging or removing the original.
    #[test]
    fn cancelled_archive_release_preserves_original() -> Result<()> {
        let fixture = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let engine = Engine::open(&fixture.join("state"))?;
        let result = (|| {
            let source = fixture.join("original");
            let archive = fixture.join("archive");
            fs::write(&source, "same content")?;
            fs::write(&archive, "same content")?;
            let id = Uuid::new_v4().to_string();
            let managed = Managed {
                item: serde_json::from_value(json!({
                    "id":id, "name":"Archive", "source":source, "destination":"Archive", "mode":"archive"
                }))?,
                enabled: true,
                awaiting_review: false,
                source_override: None,
                last_run: now(),
            };
            let job = engine.enqueue(&id, &Action::CommitArchive { cloud_confirmed: true })?;
            engine
                .db
                .execute("UPDATE jobs SET state='cancelling' WHERE id=?1", [job])?;
            engine.active.set(Some(job));
            let error = engine.release_archive(&managed, &source, &archive).unwrap_err();
            assert!(error.to_string().contains("Cancelled"));
            assert_eq!(fs::read(&source)?, b"same content");
            assert_eq!(fs::read(&archive)?, b"same content");
            assert!(!fixture.join(format!(".dropboxmate-archive-{id}")).exists());
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Cancel Linked Storage setup after copying and leave the source at its ordinary path.
    #[test]
    fn cancelled_link_setup_keeps_source_in_place() -> Result<()> {
        let fixture =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let engine = Engine::open(&fixture.join("state"))?;
        let result = (|| {
            let source = fixture.join("original");
            let destination = fixture.join("managed");
            fs::write(&source, b"original data")?;
            let managed = Managed {
                item: serde_json::from_value(json!({
                    "id":"linked", "name":"Linked", "source":source, "destination":"managed",
                    "mode":"linked"
                }))?,
                enabled: true,
                awaiting_review: false,
                source_override: None,
                last_run: 0,
            };
            let job = engine.enqueue("linked", &Action::Reconcile)?;
            assert_eq!(engine.claim()?.context("Expected Linked Storage job")?.id, job);
            engine.active.set(Some(job));
            engine.db.execute_batch(
                "CREATE TEMP TRIGGER cancel_link_after_copy AFTER INSERT ON progress
                 WHEN NEW.files = NEW.total BEGIN
                    UPDATE jobs SET state='cancelling' WHERE id=NEW.job;
                 END;",
            )?;
            let error = engine
                .link(&managed, &source, &destination)
                .err()
                .context("Linked Storage setup completed after cancellation")?;
            assert!(error.to_string().contains("Cancelled"));
            assert!(!fs::symlink_metadata(&source)?.is_symlink());
            assert_eq!(fs::read(&source)?, b"original data");
            assert_eq!(fs::read(&destination)?, b"original data");
            assert!(!fixture.join(".dropboxmate-original-linked").exists());
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Resume publication from an exact held link and keep ambiguous occupied paths intact.
    #[test]
    fn linked_reversal_recovers_a_held_link_without_overwriting() -> Result<()> {
        let fixture =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let engine = Engine::open(&fixture.join("state"))?;
        let result = (|| {
            let source = fixture.join("original");
            let dropbox = fixture.join("dropbox");
            let destination = dropbox.join("managed");
            let held = fixture.join(".dropboxmate-link-item");
            let stage = fixture.join(".dropboxmate-unlink-item");
            fs::create_dir(&dropbox)?;
            engine.set(
                "environment",
                &Environment {
                    dropbox,
                    namespace: PathBuf::from("namespace"),
                    provider: Default::default(),
                    requires_mount: false,
                },
            )?;
            fs::write(&destination, b"managed content")?;
            fs::write(&stage, b"ambiguous older stage")?;
            fs::write(&source, b"new user content")?;
            symlink(&destination, &held)?;

            let held_path = held.to_string_lossy();
            let occupied = engine.unlink("item", &source, &destination).unwrap_err();
            assert!(occupied.to_string().contains(held_path.as_ref()));
            assert_eq!(fs::read(&source)?, b"new user content");
            assert_eq!(fs::read_link(&held)?, destination);
            assert_eq!(fs::read(&stage)?, b"ambiguous older stage");

            let preserved = fixture.join("saved-user-content");
            fs::rename(&source, &preserved)?;
            fs::remove_file(&held)?;
            fs::write(&held, b"unexpected original")?;
            let unexpected = engine.unlink("item", &source, &destination).unwrap_err();
            assert!(unexpected.to_string().contains(held_path.as_ref()));
            assert!(!source.exists());
            assert_eq!(fs::read(&held)?, b"unexpected original");

            fs::remove_file(&held)?;
            symlink(&destination, &held)?;
            engine.unlink("item", &source, &destination)?;
            assert_eq!(fs::read(&source)?, b"managed content");
            assert_eq!(fs::read(&preserved)?, b"new user content");
            assert!(!fs::symlink_metadata(&source)?.is_symlink());
            assert!(fs::symlink_metadata(&held).is_err());
            assert_eq!(fs::read(&stage)?, b"ambiguous older stage");
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Stop a linked release during verification and keep the linked and retained copies.
    #[test]
    fn cancelled_linked_release_preserves_original() -> Result<()> {
        let fixture =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let engine = Engine::open(&fixture.join("state"))?;
        let result = (|| {
            let dropbox = fixture.join("dropbox");
            let destination = dropbox.join("namespace/Managed/linked");
            let source = fixture.join("original");
            let retained = fixture.join(".dropboxmate-original-linked");
            fs::create_dir_all(destination.parent().unwrap())?;
            fs::write(&destination, b"verified original")?;
            fs::write(&retained, b"verified original")?;
            symlink(&destination, &source)?;
            engine.set(
                "environment",
                &Environment {
                    dropbox,
                    namespace: PathBuf::from("namespace"),
                    provider: Default::default(),
                    requires_mount: false,
                },
            )?;
            let mut managed = Managed {
                item: serde_json::from_value(json!({
                    "id":"linked", "name":"Linked", "source":source, "destination":"linked",
                    "mode":"linked"
                }))?,
                enabled: true,
                awaiting_review: false,
                source_override: None,
                last_run: now(),
            };
            let action = Action::ReleaseLinkedOriginal;
            let job = engine.enqueue("linked", &action)?;
            engine
                .db
                .execute("UPDATE jobs SET state='cancelling' WHERE id=?1", [job])?;
            engine.active.set(Some(job));
            // Simulate a cancellation after the worker's dispatch checkpoint.
            let error = engine
                .run(&mut managed, action)
                .err()
                .context("Linked release completed after cancellation")?;
            assert!(error.to_string().contains("Cancelled"));
            assert_eq!(fs::read(&retained)?, b"verified original");
            assert_eq!(fs::read(&destination)?, b"verified original");
            assert_eq!(fs::read_link(&source)?, destination);
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Keep watching healthy sync roots when another item's destination is invalid.
    #[test]
    fn watch_roots_skips_invalid_items() -> Result<()> {
        let fixture = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let dropbox = fixture.join("dropbox");
        let managed = dropbox.join("namespace/Managed");
        let engine = Engine::open(&fixture.join("state"))?;
        let result = (|| {
            fs::create_dir_all(&managed)?;
            engine.set(
                "environment",
                &Environment {
                    dropbox,
                    namespace: PathBuf::from("namespace"),
                    provider: Default::default(),
                    requires_mount: false,
                },
            )?;
            for id in ["broken", "healthy"] {
                let source = fixture.join(id);
                fs::create_dir(&source)?;
                engine.save(&Managed {
                    item: serde_json::from_value(json!({
                        "id":id, "name":id, "source":source, "destination":id,
                        "mode":"sync", "schedule":{"kind":"continuous"}
                    }))?,
                    enabled: true,
                    awaiting_review: false,
                    source_override: None,
                    last_run: 0,
                })?;
            }
            std::os::unix::fs::symlink(managed.join("replacement"), managed.join("broken"))?;
            let roots = engine.watch_roots()?;
            assert!(roots["broken"].is_none());
            let healthy = roots["healthy"]
                .as_ref()
                .context("Missing healthy watch paths")?;
            assert_eq!(healthy.source, Some(fixture.join("healthy")));
            assert_eq!(healthy.sync_destination, Some(managed.join("healthy")));
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Ignore excluded changes on either side while retaining included changes and rescans.
    #[test]
    fn continuous_watches_skip_excluded_changes() -> Result<()> {
        let fixture =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let engine = Engine::open(&fixture.join("state"))?;
        let result = (|| {
            let dropbox = fixture.join("dropbox");
            let source = fixture.join("source");
            let destination = dropbox.join("namespace/Managed/sync");
            fs::create_dir_all(&source)?;
            fs::create_dir_all(&destination)?;
            engine.set(
                "environment",
                &Environment {
                    dropbox,
                    namespace: PathBuf::from("namespace"),
                    provider: Default::default(),
                    requires_mount: false,
                },
            )?;
            let managed = Managed {
                item: serde_json::from_value(json!({
                    "id":"sync", "name":"Sync", "source":source, "destination":"sync",
                    "mode":"sync", "schedule":{"kind":"continuous"},
                    "exclusions":["temporary", "*.scratch"]
                }))?,
                enabled: true,
                awaiting_review: false,
                source_override: None,
                last_run: 0,
            };
            engine.save(&managed)?;

            let mut invalid = managed.clone();
            invalid.item.id = "invalid".into();
            invalid.item.source = Some(fixture.join("invalid-source"));
            invalid.item.destination = "invalid-destination".into();
            invalid.item.exclusions = vec!["[".into()];
            engine.save(&invalid)?;

            let excluded_local = source.join("temporary/subfolder/deleted.txt");
            let excluded_remote = destination.join("draft.scratch");
            let no_structural_changes = BTreeSet::new();
            engine.changed(
                &[excluded_local.clone(), excluded_remote.clone()],
                &no_structural_changes,
            )?;
            assert!(
                engine.claim()?.is_none(),
                "Excluded changes should leave Activity quiet"
            );

            let included = destination.join("published.txt");
            fs::write(&included, b"updated in Dropbox")?;
            engine.changed(&[excluded_remote, included], &no_structural_changes)?;
            let job = engine
                .claim()?
                .context("A mixed burst must keep included changes")?;
            assert_eq!(job.item, "sync");
            engine.execute(job)?;
            assert_eq!(
                fs::read(source.join("published.txt"))?,
                b"updated in Dropbox"
            );

            fs::create_dir_all(excluded_local.parent().context("Expected a folder")?)?;
            fs::write(&excluded_local, b"renamed out of an exclusion")?;
            fs::rename(&excluded_local, source.join("renamed.txt"))?;
            engine.changed(
                std::slice::from_ref(&excluded_local),
                &BTreeSet::from([excluded_local.clone()]),
            )?;
            engine.execute(engine.claim()?.context("A rename can cross an exclusion")?)?;
            assert_eq!(
                fs::read(destination.join("renamed.txt"))?,
                b"renamed out of an exclusion"
            );

            engine.changed(&[excluded_local, source], &no_structural_changes)?;
            assert!(
                engine.claim()?.is_some(),
                "Root coverage requires a full scan"
            );
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Keep a single included replacement incremental and check ambiguous excluded renames.
    #[test]
    fn watched_backup_keeps_atomic_saves_incremental() -> Result<()> {
        let fixture =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let engine = Engine::open(&fixture.join("state"))?;
        let result = (|| {
            let dropbox = fixture.join("dropbox");
            let source = fixture.join("source");
            let destination = dropbox.join("namespace/Managed/backup");
            fs::create_dir_all(&source)?;
            fs::create_dir_all(&destination)?;
            engine.set(
                "environment",
                &Environment {
                    dropbox,
                    namespace: PathBuf::from("namespace"),
                    provider: Default::default(),
                    requires_mount: false,
                },
            )?;
            let managed = Managed {
                item: serde_json::from_value(json!({
                    "id":"backup", "name":"Backup", "source":source, "destination":"backup",
                    "mode":"backup", "schedule":{"kind":"continuous"},
                    "exclusions":["*.scratch"]
                }))?,
                enabled: true,
                awaiting_review: false,
                source_override: None,
                last_run: 0,
            };
            engine.save(&managed)?;
            let included = source.join("report.txt");
            fs::write(&included, b"original")?;
            engine.backup(&managed, &source, &destination)?;

            let staged = source.join("save-in-progress.scratch");
            fs::write(&staged, b"replacement")?;
            fs::rename(staged, &included)?;
            engine.changed(
                std::slice::from_ref(&included),
                &BTreeSet::from([included.clone()]),
            )?;
            let job = engine
                .claim()?
                .context("An atomic save must queue a backup")?;
            assert!(matches!(
                serde_json::from_str(&job.action)?,
                Action::Incremental { .. }
            ));
            engine.execute(job)?;
            assert_eq!(fs::read(destination.join("report.txt"))?, b"replacement");

            let excluded = source.join("report.scratch");
            fs::rename(included, &excluded)?;
            engine.changed(
                std::slice::from_ref(&excluded),
                &BTreeSet::from([excluded.clone()]),
            )?;
            let job = engine
                .claim()?
                .context("An ambiguous rename needs a full scan")?;
            assert!(matches!(
                serde_json::from_str(&job.action)?,
                Action::Reconcile
            ));
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Coalesce a sync echo while retaining real edits, root rescans and in-flight events.
    #[test]
    fn sync_watch_keeps_changes_around_a_completed_copy() -> Result<()> {
        let fixture =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let engine = Engine::open(&fixture.join("state"))?;
        let result = (|| {
            let dropbox = fixture.join("dropbox");
            let source = fixture.join("source");
            let destination = dropbox.join("namespace/Managed/sync");
            let folder = source.join("folder");
            fs::create_dir_all(&folder)?;
            fs::create_dir_all(destination.join("folder"))?;
            engine.set(
                "environment",
                &Environment {
                    dropbox,
                    namespace: PathBuf::from("namespace"),
                    provider: Default::default(),
                    requires_mount: false,
                },
            )?;
            let managed = Managed {
                item: serde_json::from_value(json!({
                    "id":"sync", "name":"Sync", "source":source, "destination":"sync",
                    "mode":"sync", "schedule":{"kind":"continuous"}
                }))?,
                enabled: true,
                awaiting_review: false,
                source_override: None,
                last_run: 0,
            };
            engine.save(&managed)?;
            let local = folder.join("file.txt");
            let remote = destination.join("folder/file.txt");
            fs::write(&local, b"older!")?;
            fs::write(&remote, b"older!")?;
            engine.baseline("sync", &files::scan(&source, &GlobSet::empty())?)?;
            fs::write(&local, b"before")?;
            engine.worker()?.sync(&managed, &source, &destination)?;
            assert_eq!(fs::read(&remote)?, b"before");

            engine.changed(std::slice::from_ref(&local), &BTreeSet::new())?;
            assert!(engine.claim()?.is_none());

            let renamed = source.join("FOLDER");
            fs::rename(&folder, &renamed)?;
            assert!(!engine.sync_events_already_reconciled(
                "sync",
                &source,
                &destination,
                &[&local],
            )?);
            fs::rename(&renamed, &folder)?;

            let modified = fs::metadata(&local)?.modified()?;
            fs::write(&local, b"edited")?;
            fs::File::options()
                .write(true)
                .open(&local)?
                .set_modified(modified)?;
            engine.changed(std::slice::from_ref(&local), &BTreeSet::new())?;
            let job = engine
                .claim()?
                .context("A same-size edit should queue a sync")?;
            fs::write(&local, b"before")?;
            engine.changed(std::slice::from_ref(&local), &BTreeSet::new())?;
            let queued: bool = engine.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE state='queued')",
                [],
                |row| row.get(0),
            )?;
            assert!(queued, "An event during a sync must remain queued");
            engine.execute(job)?;
            engine.execute(engine.claim()?.context("Expected queued sync")?)?;

            fs::write(&local, b"same on both sides")?;
            fs::write(&remote, b"same on both sides")?;
            engine.changed(std::slice::from_ref(&local), &BTreeSet::new())?;
            engine.execute(
                engine
                    .claim()?
                    .context("Both sides changed from their baseline")?,
            )?;
            engine.changed(&[source], &BTreeSet::new())?;
            assert!(
                engine.claim()?.is_some(),
                "Root coverage requires a full scan"
            );
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Keep older pending jobs visible alongside exactly 250 recent jobs.
    #[test]
    fn job_listing_keeps_older_pending_work() -> Result<()> {
        let fixture =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let mut engine = Engine::open(&fixture)?;
        let result = (|| -> Result<()> {
            engine.db.execute_batch(
                r#"INSERT INTO jobs(item, action, state, queued)
                    VALUES ('backup', '{"kind":"reconcile"}', 'queued', 0),
                           ('backup', '{"kind":"reconcile"}', 'running', 0),
                           ('backup', '{"kind":"reconcile"}', 'paused', 0),
                           ('backup', '{"kind":"reconcile"}', 'cancelling', 0),
                           ('backup', '{"kind":"reconcile"}', 'recovery_required', 0),
                           ('backup', '{"kind":"reconcile"}', 'completed', 0);
                WITH RECURSIVE history(entry) AS (
                    SELECT 1 UNION ALL SELECT entry + 1 FROM history WHERE entry < 249
                )
                INSERT INTO jobs(item, action, state, queued)
                    SELECT 'backup', '{"kind":"reconcile"}', 'cancelled', 0 FROM history;"#,
            )?;
            let newest = engine.enqueue("backup", &Action::Reconcile)?;
            let rows = engine.request(Request::Jobs)?;
            let rows = rows.as_array().context("Expected an Activity job list")?;
            assert_eq!(
                rows.len(),
                255,
                "Expected 250 recent jobs and five pending jobs"
            );
            let ids = rows.iter().map(|row| row["id"].as_i64().unwrap());
            assert!(ids.eq((7..=newest).rev().chain((1..=5).rev())));
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Keep recorded transfers for completed jobs and reset the attempt being retried.
    #[test]
    fn retry_clears_only_the_retried_attempt() -> Result<()> {
        let fixture =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let mut engine = Engine::open(&fixture)?;
        let result = (|| {
            engine.db.execute_batch(
                r#"INSERT INTO jobs(id,item,action,state,queued,started,finished,error,attempts)
                    VALUES (1,'backup','{"kind":"reconcile"}','failed',1,2,3,'read failed',1),
                           (2,'backup','{"kind":"reconcile"}','completed',4,5,6,NULL,1);
                INSERT INTO progress VALUES (1,2,1,42,'failed.txt'), (2,2,2,63,'completed.txt');
                INSERT INTO job_files VALUES (1,0,'failed.txt',42), (2,0,'completed.txt',63);
                INSERT INTO job_results VALUES (1,'{"count":1}'), (2,'{"count":0}');
                INSERT INTO transfer_estimates VALUES (1,63), (2,63);"#,
            )?;
            let queued = now();
            engine.request(Request::Retry { job: 1 })?;
            assert!(engine.request(Request::Retry { job: 2 }).is_err());
            let jobs = engine.request(Request::Jobs)?;
            let retry = &jobs[1];
            assert_eq!(retry["id"], 1);
            assert_eq!(retry["state"], "queued");
            assert!(retry["queued"].as_u64().is_some_and(|time| time >= queued));
            assert_eq!(retry["attempts"], 1);
            for key in [
                "started",
                "finished",
                "error",
                "total_files",
                "processed_files",
                "processed_bytes",
                "total_bytes",
                "current",
                "result",
            ] {
                assert!(retry[key].is_null(), "Retry should clear {key}");
            }
            assert_eq!(engine.request(Request::JobDetails { job: 1 })?, json!([]));
            assert_eq!(jobs[0]["processed_bytes"], 63);
            assert_eq!(jobs[0]["result"], json!({"count": 0}));
            assert_eq!(
                engine.request(Request::JobDetails { job: 2 })?,
                json!([{"path": "completed.txt", "bytes": 63}])
            );
            let claimed = engine.claim()?.context("The retry should be claimable")?;
            assert_eq!(claimed.id, 1);
            let jobs = engine.request(Request::Jobs)?;
            assert_eq!(jobs[1]["attempts"], 2);
            assert!(jobs[1]["finished"].is_null());
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// A retained deletion keeps its original deadline when a retry sees the old baseline.
    #[test]
    fn backup_retry_preserves_retention_deadline() -> Result<()> {
        let fixture = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let dropbox = fixture.join("dropbox");
        let source = fixture.join("source");
        let destination = dropbox.join("namespace/Managed/backup");
        let engine = Engine::open(&fixture.join("state"))?;
        let result = (|| {
            fs::create_dir(&source)?;
            fs::create_dir_all(&destination)?;
            engine.set(
                "environment",
                &Environment {
                    dropbox,
                    namespace: PathBuf::from("namespace"),
                    provider: Default::default(),
                    requires_mount: false,
                },
            )?;
            let managed = Managed {
                item: serde_json::from_value(json!({
                    "id":"backup", "name":"Backup", "destination":"backup", "mode":"backup",
                    "deletion":"retain", "retention_seconds":60
                }))?,
                enabled: true,
                awaiting_review: false,
                source_override: None,
                last_run: 0,
            };
            let retained = destination.join("deleted");
            fs::write(&retained, b"retained")?;
            let digest = files::hash(&retained)?;
            engine.baseline(
                "backup",
                &Inventory::from([("deleted".into(), digest.clone())]),
            )?;
            engine.db.execute(
                "INSERT INTO retained_deletions VALUES ('backup','deleted',?1,?2)",
                params![digest, now() - 61],
            )?;

            engine.backup(&managed, &source, &destination)?;

            ensure!(
                !retained.exists(),
                "Retry restarted an elapsed retention deadline"
            );
            let version = fs::read_dir(engine.root()?.join("Recovery/backup"))?
                .next()
                .context("Expected one Recovery version")??;
            assert_eq!(fs::read(version.path().join("deleted"))?, b"retained");
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// Base interval scheduling on transfer attempts and keep one pending reconciliation.
    #[test]
    fn schedules_intervals_independently_of_diagnostics() -> Result<()> {
        let state = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let engine = Engine::open(&state)?;
        let result = (|| {
            engine.save(&Managed {
                item: serde_json::from_value(json!({
                    "id":"interval", "name":"Interval", "destination":"Interval", "mode":"backup",
                    "schedule":{"kind":"interval","seconds":300,"catch_up":true}
                }))?,
                enabled: true,
                awaiting_review: false,
                source_override: None,
                last_run: 0,
            })?;
            let check = engine.enqueue("interval", &Action::Preflight)?;
            engine
                .db
                .execute("UPDATE jobs SET state='completed' WHERE id=?1", [check])?;
            let timestamp = now();
            engine.db.execute(
                "INSERT INTO jobs(item,action,state,queued) VALUES ('interval','unreadable','completed',?1)",
                [timestamp],
            )?;
            engine.schedule(timestamp, false)?;
            let due = engine.claim()?.context("A source check postponed a due backup")?;
            assert!(matches!(
                serde_json::from_str(&due.action)?,
                Action::Reconcile
            ));

            engine
                .db
                .execute("UPDATE jobs SET state='failed' WHERE id=?1", [due.id])?;
            engine.schedule(timestamp, false)?;
            assert!(
                engine.claim()?.is_none(),
                "A failed backup needs an interval before retry"
            );

            let queued = engine.enqueue("interval", &Action::Reconcile)?;
            engine.db.execute(
                "UPDATE jobs SET queued=?1 WHERE id IN (?2,?3)",
                params![timestamp - 301, due.id, queued],
            )?;
            engine.schedule(timestamp, false)?;
            let pending: u64 = engine.db.query_row(
                "SELECT COUNT(*) FROM jobs WHERE state='queued'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(
                pending, 1,
                "Do not duplicate a pending manual reconciliation"
            );
            assert_eq!(
                engine.claim()?.context("Manual backup was removed")?.id,
                queued
            );
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(state)?;
        result
    }

    /// Quiet a confirmed release while its original is absent, then resume when it reappears.
    #[test]
    fn scheduled_archive_waits_for_its_released_original() -> Result<()> {
        let fixture =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let mut engine = Engine::open(&fixture.join("state"))?;
        let result = (|| {
            let dropbox = fixture.join("dropbox");
            let source = fixture.join("original.txt");
            fs::create_dir(&dropbox)?;
            let archived = dropbox.join("namespace/Archives/archive.txt");
            engine.set(
                "environment",
                &Environment {
                    dropbox,
                    namespace: PathBuf::from("namespace"),
                    provider: Default::default(),
                    requires_mount: false,
                },
            )?;
            let mut managed = Managed {
                item: serde_json::from_value(json!({
                    "id":"archive", "name":"Archive", "source":source, "destination":"archive.txt",
                    "mode":"archive", "schedule":{"kind":"interval","seconds":10,"catch_up":true}
                }))?,
                enabled: true,
                awaiting_review: false,
                source_override: None,
                last_run: now() - 60,
            };
            engine.save(&managed)?;

            engine.schedule(now(), false)?;
            let first = engine
                .claim()?
                .context("An unconfirmed missing source must report a failure")?;
            let failed = first.id;
            engine.execute(first)?;
            assert_eq!(engine.request(Request::Jobs)?[0]["state"], "failed");
            engine.db.execute(
                "UPDATE jobs SET queued=?1 WHERE id=?2",
                params![managed.last_run, failed],
            )?;
            let release = engine.enqueue("archive", &Action::CommitArchive { cloud_confirmed: true })?;
            assert_eq!(engine.claim()?.context("Expected archive release")?.id, release);
            assert!(engine.skip_absent_archive(&managed, Some(&source))?);
            assert_eq!(engine.listing()?[0]["status"]["archive_released"], false);
            engine.db.execute("UPDATE jobs SET state='cancelled' WHERE id=?1", [release])?;

            engine.db.execute(
                "INSERT INTO archive_state VALUES ('archive',?1,?2)",
                params![managed.last_run, now()],
            )?;
            fs::create_dir_all(archived.parent().context("Expected archive parent")?)?;
            fs::write(&archived, b"previous archive contents")?;
            assert_eq!(engine.listing()?[0]["status"]["archive_released"], true);
            assert_eq!(engine.listing()?[0]["status"]["backup_overdue"], false);
            engine.schedule(now(), false)?;
            assert!(engine.claim()?.is_none());

            managed.item.schedule = Schedule::Continuous;
            engine.save(&managed)?;
            engine.schedule(now(), true)?;
            engine.changed(std::slice::from_ref(&source), &BTreeSet::new())?;
            assert!(engine.claim()?.is_none());
            let roots = engine.watch_roots()?;
            let archive_paths = roots["archive"]
                .as_ref()
                .context("Missing archive watch paths")?;
            assert_eq!(archive_paths.source.as_deref(), Some(source.as_path()));

            fs::write(&source, b"restored local contents")?;
            assert_eq!(engine.listing()?[0]["status"]["archive_released"], false);
            engine.changed(std::slice::from_ref(&source), &BTreeSet::new())?;
            engine.execute(
                engine
                    .claim()?
                    .context("A restored source must resume continuous work")?,
            )?;
            assert_eq!(engine.request(Request::Jobs)?[0]["state"], "completed");
            assert!(engine.listing()?[0]["status"]["cloud_confirmed"].is_null());
            assert_eq!(fs::read(&archived)?, b"restored local contents");
            let version = fs::read_dir(engine.recovery_directory("archive")?)?
                .next()
                .context("Expected previous archive version")??
                .path();
            assert_eq!(fs::read(version.join("archive.txt"))?, b"previous archive contents");

            managed.enabled = false;
            engine.save(&managed)?;
            engine.schedule(now(), true)?;
            engine.changed(&[source], &BTreeSet::new())?;
            assert!(engine.claim()?.is_none());
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(fixture)?;
        result
    }

    /// A quiet continuous backup queues one reconcile when a retained deletion becomes due.
    #[test]
    fn schedules_due_continuous_retention() -> Result<()> {
        let state = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let mut engine = Engine::open(&state)?;
        let result = (|| {
            let mut managed = Managed {
                item: serde_json::from_value(json!({
                    "id":"backup", "name":"Backup", "destination":"Backup", "mode":"backup",
                    "schedule":{"kind":"continuous"}, "deletion":"retain", "retention_seconds":60
                }))?,
                enabled: true,
                awaiting_review: false,
                source_override: None,
                last_run: 0,
            };
            engine.save(&managed)?;
            let timestamp = now();
            engine.db.execute(
                "INSERT INTO retained_deletions VALUES ('backup','file','hash',?1)",
                [timestamp],
            )?;
            engine.schedule(timestamp, false)?;
            ensure!(engine.claim()?.is_none(), "Retention has not elapsed");

            engine.db.execute(
                "UPDATE retained_deletions SET observed=?1",
                [timestamp - 61],
            )?;
            managed.enabled = false;
            engine.save(&managed)?;
            engine.schedule(timestamp, false)?;
            ensure!(engine.claim()?.is_none(), "Suspended items must stay idle");

            managed.enabled = true;
            engine.save(&managed)?;
            engine.schedule(timestamp, false)?;
            engine.schedule(timestamp, false)?;
            let job = engine.claim()?.context("Expired retention should queue a reconcile")?;
            assert!(matches!(serde_json::from_str(&job.action)?, Action::Reconcile));
            engine.db.execute(
                "UPDATE jobs SET state='failed',finished=?1 WHERE id=?2",
                params![timestamp, job.id],
            )?;
            engine.schedule(timestamp, false)?;
            ensure!(engine.claim()?.is_none(), "Failed jobs must not be immediately requeued");
            engine.db.execute(
                "UPDATE jobs SET finished=?1 WHERE id=?2",
                params![timestamp - RETENTION_RETRY_SECONDS - 1, job.id],
            )?;
            engine.request(Request::Retry { job: job.id })?;
            engine.request(Request::Cancel { job: job.id })?;
            engine.schedule(timestamp, false)?;
            ensure!(engine.claim()?.is_none(), "Cancelling a queued retry must restart the delay");
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(state)?;
        result
    }
}
