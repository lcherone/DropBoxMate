//! Recovery inventory and local database maintenance.

use super::{Conflict, Engine, Managed, Mode, files};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    ops::Bound::{Included, Unbounded},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};
use unicode_normalization::{UnicodeNormalization, is_nfc};
use uuid::Uuid;

const TRASH_CATEGORIES: [&str; 3] = ["excluded_backup", "excluded_recovery", "untracked"];
const PREVIEW_PAGE_SIZE: usize = 64;
const RECOVERY_VERSION_DEPTH: usize = 2;
const RECENT_COARSE_PREFIX: &str = "recent-coarse:";

/// Coverage of candidates that could not be inspected in a Cleanup scan.
#[derive(Default)]
struct CleanupCoverage {
    skipped_offline: bool,
    skipped_backups: usize,
}

impl Engine {
    /// Return the existing history folder for Finder without creating or enumerating it.
    pub(super) fn existing_recovery_folder(&self, id: &str) -> Result<Value> {
        let item = self.item(id)?;
        let folder = files::checked(&self.recovery_directory(&item.item.id)?)?;
        Ok(json!(existing_metadata(&folder)?
            .filter(fs::Metadata::is_dir)
            .map(|_| folder)))
    }

    /// Return individual entries for existing clients.
    pub(super) fn scan_cleanup(&self, include_excluded: bool) -> Result<Value> {
        let mut versions = Vec::new();
        let coverage = self.visit_cleanup(include_excluded, true, |entry| {
            versions.push(entry);
            Ok(())
        })?;
        versions.sort_by_key(|version| std::cmp::Reverse(version["modified"].as_i64()));
        Ok(
            json!({"versions": versions, "skipped_offline": coverage.skipped_offline,
                  "skipped_backups": coverage.skipped_backups,
                  "database": self.cleanup_database_size()?}),
        )
    }

    /// Summarise a scan and retain its exact candidates in a disk-backed temporary table.
    pub(super) fn plan_cleanup(&self) -> Result<Value> {
        self.db.execute_batch(
            "PRAGMA temp_store=FILE;
             CREATE TEMP TABLE IF NOT EXISTS cleanup_plan (token TEXT NOT NULL);
             CREATE TEMP TABLE IF NOT EXISTS cleanup_entries (
                 id INTEGER PRIMARY KEY, category TEXT NOT NULL, path TEXT NOT NULL,
                 identity TEXT NOT NULL, search_path TEXT
             );
             CREATE INDEX IF NOT EXISTS temp.cleanup_entries_by_category ON cleanup_entries(category,id);",
        )?;
        let transaction = self.db.unchecked_transaction()?;
        transaction.execute_batch("DELETE FROM cleanup_plan; DELETE FROM cleanup_entries;")?;
        let token = Uuid::new_v4().to_string();
        transaction.execute("INSERT INTO cleanup_plan VALUES (?1)", [&token])?;
        let mut groups = BTreeMap::<&str, CleanupGroup>::new();
        let coverage = {
            let mut save = transaction.prepare(
                "INSERT INTO cleanup_entries(category,path,identity,search_path) VALUES (?1,?2,?3,?4)",
            )?;
            self.visit_cleanup(true, false, |entry| {
                let category = if entry["protected"] == true {
                    "protected"
                } else if entry["managed_backup"] == true {
                    "excluded_backup"
                } else if entry["excluded"] == true {
                    "excluded_recovery"
                } else if entry["source"].is_null() {
                    "untracked"
                } else {
                    "history"
                };
                let group = groups.entry(category).or_default();
                group.count += 1;
                group.bytes = group
                    .bytes
                    .saturating_add(entry["local_bytes"].as_u64().unwrap_or_default());
                group.partial |= entry["incomplete"] == true;
                if TRASH_CATEGORIES.contains(&category) {
                    let path = entry["path"].as_str().context("Missing Cleanup path")?;
                    let search_path: Option<String> = (!is_nfc(path)).then(|| path.nfc().collect());
                    save.execute(params![
                        category,
                        path,
                        entry["identity"].as_str(),
                        search_path
                    ])?;
                }
                Ok(())
            })?
        };
        transaction.commit()?;
        Ok(
            json!({"token": token, "preview_available": true, "preview_search_available": true,
                  "reference_protection": true, "groups": groups,
                  "skipped_offline": coverage.skipped_offline, "skipped_backups": coverage.skipped_backups,
                  "database": self.cleanup_database_size()?}),
        )
    }

    /// Return the current plan token, if this cleanup worker has completed a scan.
    fn cleanup_plan_token(&self) -> Option<String> {
        self.db
            .query_row("SELECT token FROM cleanup_plan", [], |row| row.get(0))
            .optional()
            .unwrap_or(None)
    }

    /// Page over the scan's recorded paths without rechecking or opening files.
    pub(super) fn cleanup_preview(
        &self,
        token: &str,
        category: &str,
        after: i64,
        query: &str,
    ) -> Result<Value> {
        ensure!(
            self.cleanup_plan_token().as_deref() == Some(token),
            "Scan Cleanup again before reviewing items."
        );
        ensure!(
            TRASH_CATEGORIES.contains(&category),
            "Choose a cleanup category."
        );
        ensure!(after >= 0, "Choose a valid Cleanup page.");
        let query: String = query.nfc().collect();
        let mut statement = if query.is_empty() {
            self.db.prepare(
                "SELECT id,path FROM cleanup_entries
                 WHERE category=?1 AND id>?2 ORDER BY id LIMIT ?3",
            )?
        } else {
            self.db.prepare(
                "SELECT id,path FROM cleanup_entries
                 WHERE category=?1 AND id>?2 AND instr(coalesce(search_path,path),?4)>0
                 ORDER BY id LIMIT ?3",
            )?
        };
        let limit = PREVIEW_PAGE_SIZE + 1;
        let mut rows = if query.is_empty() {
            statement.query(params![category, after, limit])?
        } else {
            statement.query(params![category, after, limit, query])?
        };
        let mut paths = Vec::<String>::with_capacity(PREVIEW_PAGE_SIZE);
        let mut next = after;
        while paths.len() < PREVIEW_PAGE_SIZE {
            let Some(row) = rows.next()? else { break };
            next = row.get(0)?;
            paths.push(row.get(1)?);
        }
        let done = paths.len() < PREVIEW_PAGE_SIZE || rows.next()?.is_none();
        let mut page = json!({"paths": paths, "next": next, "done": done});
        if !query.is_empty() && after == 0 {
            let total: u64 = self.db.query_row(
                "SELECT COUNT(*) FROM cleanup_entries
                 WHERE category=?1 AND instr(coalesce(search_path,path),?2)>0",
                params![category, query],
                |row| row.get(0),
            )?;
            page["total"] = json!(total);
        }
        Ok(page)
    }

    /// Return a bounded batch from the reviewed plan and skip entries that are no longer eligible.
    pub(super) fn cleanup_batch(
        &self,
        token: &str,
        categories: &[String],
        after: i64,
    ) -> Result<Value> {
        self.ensure_cleanup_idle()?;
        ensure!(
            self.cleanup_plan_token().as_deref() == Some(token),
            "Scan Cleanup again before moving files to Trash."
        );
        ensure!(
            !categories.is_empty()
                && categories
                    .iter()
                    .all(|category| TRASH_CATEGORIES.contains(&category.as_str())),
            "Choose a cleanup category."
        );
        let selection = serde_json::to_string(categories)?;
        // Keep the existing row-id traversal for batches spanning multiple categories.
        let mut statement = self.db.prepare(
            "SELECT id, category, path, identity FROM cleanup_entries NOT INDEXED
             WHERE id > ?1 AND category IN (SELECT value FROM json_each(?2))
             ORDER BY id LIMIT 128",
        )?;
        let mut paths = Vec::new();
        let mut next = after;
        let mut skipped = 0;
        let mut count = 0;
        let root = self.cleanup_root()?;
        let conflicts = self.cleanup_conflicts()?;
        let items = self.items()?;
        let (rules, skipped_backups) = if categories
            .iter()
            .any(|category| category == "excluded_backup")
        {
            self.cleanup_backup_rules(&items)?
        } else {
            (Vec::new(), 0)
        };
        let mut recovery_sources = self
            .db
            .prepare("SELECT source FROM recovery_sources WHERE version=?1")?;
        for row in statement.query_map(params![after, selection], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })? {
            let (id, category, path, identity) = row?;
            next = id;
            count += 1;
            let candidate = Path::new(&path);
            let mut validate = || -> Result<PathBuf> {
                let checked = checked_selection(candidate, &identity)?;
                if category == "excluded_backup" {
                    ensure!(
                        matches_backup_exclusion(&checked, &rules),
                        "The backup exclusion changed."
                    );
                } else {
                    let relative = checked.strip_prefix(&root)?;
                    ensure!(
                        valid_recovery(relative) && !has_conflict_copy(&conflicts, &checked),
                        "The Recovery copy is no longer eligible."
                    );
                    let source: Option<String> = recovery_sources
                        .query_row([&path], |row| row.get(0))
                        .optional()?;
                    if category == "untracked" {
                        ensure!(
                            source.is_none(),
                            "The Recovery copy now has a recorded source."
                        );
                    } else {
                        let id = relative.iter().next().context("Missing Recovery item")?;
                        let item = items
                            .iter()
                            .find(|item| id == item.item.id.as_str())
                            .context("Missing managed item")?;
                        let source = source.context("Missing original source")?;
                        ensure!(
                            matches_exclusion(Path::new(&source), &Self::exclusions(&item.item)?),
                            "The Recovery exclusion changed."
                        );
                    }
                }
                Ok(checked)
            };
            match validate() {
                Ok(path) => paths.push(path),
                Err(_) => skipped += 1,
            }
        }
        if paths.iter().any(|path| path.starts_with(&root)) {
            // An item may have been registered while the batch was checking the filesystem.
            let references = self.cleanup_reference_paths(&root, &self.items()?)?;
            let before = paths.len();
            paths.retain(|path| !has_recovery_reference(&references, path));
            skipped += before - paths.len();
        }
        Ok(
            json!({"paths": paths, "skipped": skipped, "skipped_backups": skipped_backups,
                   "next": next, "done": count < 128}),
        )
    }

    /// Visit Recovery and excluded backup entries without retaining each result in memory.
    fn visit_cleanup(
        &self,
        include_excluded: bool,
        include_names: bool,
        mut visit: impl FnMut(Value) -> Result<()>,
    ) -> Result<CleanupCoverage> {
        let mut coverage = CleanupCoverage::default();
        if self.get::<super::Environment>("environment")?.is_some() {
            let root = self.cleanup_root()?;
            let items = self.items()?;
            let conflicts = self.cleanup_conflicts()?;
            let references = self.cleanup_reference_paths(&root, &items)?;
            let mut query = self
                .db
                .prepare("SELECT source FROM recovery_sources WHERE version=?1")?;
            for item in directories(&root, &mut coverage.skipped_offline)? {
                let item = item?;
                let managed = items
                    .iter()
                    .find(|managed| item.file_name() == managed.item.id.as_str());
                let rules = managed
                    .map(|managed| Self::exclusions(&managed.item))
                    .transpose()?;
                for version in directories(&item.path(), &mut coverage.skipped_offline)? {
                    let version = version?;
                    let path = version.path();
                    let info = version.metadata()?;
                    let source: Option<String> = query
                        .query_row([path.to_str()], |row| row.get(0))
                        .optional()?;
                    let excluded =
                        source
                            .as_ref()
                            .zip(rules.as_ref())
                            .is_some_and(|(source, rules)| {
                                Path::new(source).ancestors().any(|part| {
                                    !part.as_os_str().is_empty() && rules.is_match(part)
                                })
                            });
                    let inventory = cleanup_inventory(&path)?;
                    let names: Vec<_> = if !include_names || offline(&info) {
                        Vec::new()
                    } else {
                        fs::read_dir(&path)?
                            .take(3)
                            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
                            .collect::<io::Result<_>>()?
                    };
                    visit(json!({
                        "path": path, "identity": inventory.identity, "modified": info.mtime(),
                        "item": managed.map(|managed| &managed.item.name),
                        "source": source, "excluded": excluded, "names": names,
                        "local_bytes": inventory.bytes, "incomplete": inventory.incomplete,
                        "protected": has_conflict_copy(&conflicts, &path)
                            || has_recovery_reference(&references, &path)
                    }))?;
                }
            }
            if include_excluded {
                let managed_root = self.root()?.join("Managed");
                for managed in items.iter().filter(|managed| {
                    managed.item.mode == Mode::Backup && !managed.item.exclusions.is_empty()
                }) {
                    let Some(destination) = self.cleanup_backup_path(managed, &managed_root)?
                    else {
                        coverage.skipped_backups += 1;
                        continue;
                    };
                    let Some(info) = existing_metadata(&destination)? else {
                        continue;
                    };
                    if !info.is_dir() {
                        continue;
                    }
                    let rules = Self::exclusions(&managed.item)?;
                    files::visit_metadata_tree(&destination, files::DirectoryOrder::Native, |path, info| {
                        let relative = path.strip_prefix(&destination)?;
                        if !relative.as_os_str().is_empty() && rules.is_match(relative) {
                            if !info.is_symlink() {
                                let inventory = cleanup_inventory(path)?;
                                visit(json!({
                                    "path": path, "source": relative, "item": managed.item.name,
                                    "modified": info.mtime(), "identity": inventory.identity,
                                    "local_bytes": inventory.bytes, "incomplete": inventory.incomplete,
                                    "excluded": true, "managed_backup": true
                                }))?;
                            }
                            return Ok(false);
                        }
                        if info.is_dir() && offline(info) {
                            coverage.skipped_offline = true;
                            return Ok(false);
                        }
                        Ok(true)
                    })?;
                }
            }
        }
        Ok(coverage)
    }

    /// Record the original relative path for newly preserved backup copies.
    pub(super) fn recover_backup_entry(
        &self,
        id: &str,
        destination: &Path,
        source: &Path,
        digest: &str,
    ) -> Result<()> {
        let copy = self.recover_entry(id, &Self::entry(destination, source), digest)?;
        let version = copy
            .parent()
            .context("Missing Recovery version directory")?;
        self.db.execute(
            "INSERT INTO recovery_sources(version,source) VALUES (?1,?2)",
            [version.to_str(), source.to_str()],
        )?;
        Ok(())
    }

    /// Revalidate the selected version before the desktop moves it to the system Trash.
    pub(super) fn review_cleanup_version(
        &self,
        path: &Path,
        reviewed_identity: &str,
    ) -> Result<Value> {
        self.ensure_cleanup_idle()?;
        let path = checked_selection(path, reviewed_identity)?;
        let root = self.cleanup_root()?;
        if let Ok(relative) = path.strip_prefix(&root) {
            ensure!(
                fs::symlink_metadata(&path)?.is_dir() && valid_recovery(relative),
                "Select an individual Recovery version."
            );
            ensure!(
                !has_conflict_copy(&self.cleanup_conflicts()?, &path),
                "Resolve the conflict before removing its Recovery copy."
            );
            let references = self.cleanup_reference_paths(&root, &self.items()?)?;
            ensure!(
                !has_recovery_reference(&references, &path),
                "Remove or remap the Dropbox Reference before removing this Recovery copy."
            );
        } else {
            let (rules, _) = self.cleanup_backup_rules(&self.items()?)?;
            ensure!(
                matches_backup_exclusion(&path, &rules),
                "This entry no longer matches an exclusion on a backup item."
            );
        }
        Ok(json!(path))
    }

    /// Isolate individual linked backup destinations while preserving shared and I/O errors.
    fn cleanup_backup_path(
        &self,
        managed: &Managed,
        managed_root: &Path,
    ) -> Result<Option<PathBuf>> {
        match self.paths(managed) {
            Ok((_, destination)) => Ok(Some(destination)),
            Err(error)
                if error
                    .downcast_ref::<files::SymbolicLink>()
                    .is_some_and(|link| {
                        link.0 != managed_root && link.0.starts_with(managed_root)
                    }) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Resolve the current destinations and rules for backups that can be cleaned up.
    fn cleanup_backup_rules(
        &self,
        items: &[Managed],
    ) -> Result<(Vec<(PathBuf, globset::GlobSet)>, usize)> {
        let managed_root = self.root()?.join("Managed");
        let mut rules = Vec::new();
        let mut skipped = 0;
        for entry in items
            .iter()
            .filter(|entry| entry.item.mode == Mode::Backup && !entry.item.exclusions.is_empty())
        {
            if let Some(destination) = self.cleanup_backup_path(entry, &managed_root)? {
                rules.push((destination, Self::exclusions(&entry.item)?));
            } else {
                skipped += 1;
            }
        }
        Ok((rules, skipped))
    }

    /// Compact unused pages while no operation is using the database.
    pub(super) fn compact_database(&self) -> Result<Value> {
        self.ensure_cleanup_idle()?;
        self.db.execute_batch("VACUUM")?;
        let busy: i64 = self
            .db
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        ensure!(
            busy == 0,
            "Another connection is using the database. Try again when it is idle."
        );
        self.cleanup_database_size()
    }

    /// Check that the service has no worker using Recovery or the database.
    fn ensure_cleanup_idle(&self) -> Result<()> {
        let busy: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE state IN ('running','paused','cancelling'))",
            [],
            |row| row.get(0),
        )?;
        ensure!(
            !busy,
            "Wait for running operations to finish before cleaning up."
        );
        Ok(())
    }

    /// Resolve the configured Recovery directory without accepting aliases.
    fn cleanup_root(&self) -> Result<PathBuf> {
        files::checked(&self.root()?.join("Recovery"))
    }

    /// Read copies referenced by unresolved local conflicts.
    fn cleanup_conflicts(&self) -> Result<BTreeSet<PathBuf>> {
        let mut query = self.db.prepare("SELECT data FROM conflicts")?;
        query
            .query_map([], |row| row.get::<_, String>(0))?
            .map(|row| files::checked(&serde_json::from_str::<Conflict>(&row?)?.preserved))
            .collect()
    }

    /// Index registered references by the Recovery version or ancestor they cover.
    fn cleanup_reference_paths(&self, root: &Path, items: &[Managed]) -> Result<BTreeSet<PathBuf>> {
        let mut items = items
            .iter()
            .filter(|item| item.item.mode == Mode::Reference)
            .peekable();
        let mut references = BTreeSet::new();
        if items.peek().is_none() {
            return Ok(references);
        }
        let dropbox = self.environment()?.dropbox;
        let disk_root = files::path_with_disk_spelling(root)
            .map(|(path, _)| path)
            .unwrap_or_else(|| root.to_owned());
        let depth = root.components().count() + RECOVERY_VERSION_DEPTH;
        for item in items {
            let target = dropbox.join(&item.item.destination);
            // Resolving only the version prefix also covers a reference to a missing child.
            let prefix: PathBuf = target.components().take(depth).collect();
            let disk_path = files::path_with_disk_spelling(&prefix)
                .map(|(path, _)| path)
                .unwrap_or(prefix);
            if disk_root.starts_with(&disk_path) {
                return Ok(BTreeSet::from([root.to_owned()]));
            }
            if let Ok(relative) = disk_path.strip_prefix(&disk_root) {
                references.insert(root.join(relative));
            }
        }
        Ok(references)
    }

    /// Report database and write-ahead log sizes alongside unused database pages.
    fn cleanup_database_size(&self) -> Result<Value> {
        let page_size: u64 = self
            .db
            .query_row("PRAGMA page_size", [], |row| row.get(0))?;
        let unused: u64 = self
            .db
            .query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
        let wal_size = match fs::metadata(self.state.join("local.sqlite3-wal")) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        Ok(json!({
            "bytes": fs::metadata(self.state.join("local.sqlite3"))?.len() + wal_size,
            "unused_bytes": page_size * unused
        }))
    }
}

/// Find a protected path at or below the version without scanning other versions.
fn has_conflict_copy(conflicts: &BTreeSet<PathBuf>, version: &Path) -> bool {
    conflicts
        .range::<Path, _>((Included(version), Unbounded))
        .next()
        .is_some_and(|entry| entry.starts_with(version))
}

/// Check the version, its item directory and the Recovery root for a registered reference.
fn has_recovery_reference(references: &BTreeSet<PathBuf>, version: &Path) -> bool {
    !references.is_empty()
        && version
            .ancestors()
            .take(RECOVERY_VERSION_DEPTH + 1)
            .any(|ancestor| references.contains(ancestor))
}

/// Totals for a single cleanup category.
#[derive(Default, Serialize)]
struct CleanupGroup {
    count: usize,
    bytes: u64,
    partial: bool,
}

/// Verify that a scanned entry and its descendants still match the reviewed metadata.
fn checked_selection(path: &Path, expected: &str) -> Result<PathBuf> {
    let recent_change = "This entry contains a file that changed too recently to verify on this volume. Scan again before moving it to Trash.";
    ensure!(
        !expected.starts_with(RECENT_COARSE_PREFIX),
        "{recent_change}"
    );
    let path = files::checked(path)?;
    let inventory = cleanup_inventory(&path)?;
    ensure!(
        !inventory.incomplete,
        "This entry contains online-only folders. Make them available and scan again."
    );
    ensure!(
        !inventory.identity.starts_with(RECENT_COARSE_PREFIX),
        "{recent_change}"
    );
    ensure!(
        inventory.identity == expected,
        "This entry changed. Scan again before moving it to Trash."
    );
    Ok(path)
}

/// Match a path or one of its nonempty ancestors against policy exclusions.
fn matches_exclusion(path: &Path, rules: &globset::GlobSet) -> bool {
    path.ancestors()
        .any(|part| !part.as_os_str().is_empty() && rules.is_match(part))
}

/// Limit Dropbox cleanup to a current backup destination and its exclusions.
fn matches_backup_exclusion(path: &Path, rules: &[(PathBuf, globset::GlobSet)]) -> bool {
    rules.iter().any(|(root, rules)| {
        path.strip_prefix(root)
            .is_ok_and(|relative| matches_exclusion(relative, rules))
    })
}

/// Recognise a version directory directly under a Recovery item.
fn valid_recovery(relative: &Path) -> bool {
    relative.iter().count() == RECOVERY_VERSION_DEPTH && relative.iter().all(is_uuid)
}

/// Stream Recovery directories and skip missing or evicted parents.
fn directories(
    path: &Path,
    skipped_offline: &mut bool,
) -> Result<impl Iterator<Item = io::Result<fs::DirEntry>> + use<>> {
    let entries = if fs::symlink_metadata(path).is_ok_and(|metadata| offline(&metadata)) {
        *skipped_offline = true;
        None
    } else {
        match fs::read_dir(path) {
            Ok(entries) => Some(entries),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        }
    };
    Ok(entries
        .into_iter()
        .flatten()
        .filter_map(|result| match result {
            Ok(entry) if is_uuid(&entry.file_name()) => match entry.file_type() {
                Ok(kind) if kind.is_dir() => Some(Ok(entry)),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            },
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        }))
}

/// Check the directory naming scheme used for managed Recovery.
fn is_uuid(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| Uuid::parse_str(name).is_ok())
}

/// Allocated size and metadata identity of a cleanup candidate.
struct CleanupInventory {
    identity: String,
    bytes: u64,
    incomplete: bool,
}

/// Walk one candidate without opening files or enumerating online-only folders.
fn cleanup_inventory(path: &Path) -> Result<CleanupInventory> {
    let mut bytes = 0_u64;
    let mut incomplete = false;
    let mut changed_in_scan_second = false;
    let started = super::now();
    let mut identity = [0; blake3::OUT_LEN];
    files::visit_metadata_tree(path, files::DirectoryOrder::Native, |entry, metadata| {
        let is_offline = offline(metadata);
        let skip = metadata.is_dir() && is_offline;
        incomplete |= skip;
        bytes = bytes.saturating_add(metadata.blocks().saturating_mul(512));
        // A later write in the same filesystem second could leave all timestamps unchanged.
        changed_in_scan_second |= metadata.is_file()
            && metadata.ctime_nsec() == 0
            && u64::try_from(metadata.ctime()).is_ok_and(|changed| changed >= started);

        let mut revision = blake3::Hasher::new();
        revision.update(&metadata.dev().to_le_bytes());
        revision.update(&metadata.ino().to_le_bytes());
        revision.update(&metadata.len().to_le_bytes());
        revision.update(&metadata.mtime().to_le_bytes());
        revision.update(&metadata.mtime_nsec().to_le_bytes());
        revision.update(&metadata.ctime().to_le_bytes());
        revision.update(&metadata.ctime_nsec().to_le_bytes());
        revision.update(&[u8::from(is_offline)]);
        revision.update(entry.strip_prefix(path)?.as_os_str().as_bytes());
        // Combine path-bound digests without depending on directory enumeration order.
        for (combined, current) in identity.iter_mut().zip(revision.finalize().as_bytes()) {
            *combined ^= current;
        }
        Ok(!skip)
    })?;
    let digest = blake3::Hash::from_bytes(identity).to_hex();
    Ok(CleanupInventory {
        identity: if changed_in_scan_second {
            format!("{RECENT_COARSE_PREFIX}{digest}")
        } else {
            digest.to_string()
        },
        bytes,
        incomplete,
    })
}

/// Check whether File Provider has evicted the entry.
fn offline(metadata: &fs::Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    metadata.st_flags() & 0x4000_0000 != 0
}

/// Get metadata for an existing path without opening file contents.
fn existing_metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::super::Environment;
    use super::*;
    use std::os::unix::fs::symlink;

    /// Only a protected copy in the selected version can keep that version out of Cleanup.
    #[test]
    fn conflict_lookup_matches_path_components() {
        let conflicts = BTreeSet::from([
            PathBuf::from("/Recovery/item/a-history/file.txt"),
            PathBuf::from("/Recovery/item/a/deep/file.txt"),
            PathBuf::from("/Recovery/item/b"),
        ]);
        assert!(has_conflict_copy(&conflicts, Path::new("/Recovery/item/a")));
        assert!(has_conflict_copy(&conflicts, Path::new("/Recovery/item/b")));
        assert!(!has_conflict_copy(
            &conflicts,
            Path::new("/Recovery/item/a-h")
        ));
        assert!(!has_conflict_copy(
            &conflicts,
            Path::new("/Recovery/item/b/deep")
        ));
    }
    /// An ambiguous review remains unusable after the timestamp interval passes.
    #[test]
    fn cleanup_rejects_a_review_with_recent_whole_second_changes() -> Result<()> {
        let temp = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let temp = files::system_alias(&temp);
        fs::create_dir(&temp)?;
        let result = (|| -> Result<()> {
            let file = temp.join("candidate");
            fs::write(&file, b"unchanged bytes")?;
            let current = cleanup_inventory(&file)?.identity;
            let previous = format!(
                "{RECENT_COARSE_PREFIX}{}",
                current.trim_start_matches(RECENT_COARSE_PREFIX)
            );
            let error = checked_selection(&file, &previous).unwrap_err();
            assert!(error.to_string().contains("changed too recently"));
            assert_eq!(fs::read(&file)?, b"unchanged bytes");
            fs::remove_file(&file)?;
            let no_rewalk = checked_selection(&file, &previous).unwrap_err();
            assert_eq!(no_rewalk.to_string(), error.to_string());
            Ok(())
        })();
        fs::remove_dir_all(temp)?;
        result
    }

    /// Page over one exact full group without borrowing adjacent categories or reopening its paths.
    #[test]
    fn cleanup_preview_is_scoped_to_the_active_plan() -> Result<()> {
        let temp = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let engine = Engine::open(&temp)?;
        let result = (|| -> Result<()> {
            assert!(engine.cleanup_preview("absent", "untracked", 0, "").is_err());
            let plan = engine.plan_cleanup()?;
            let token = plan["token"].as_str().context("Expected plan token")?;
            let paths = (0..PREVIEW_PAGE_SIZE)
                .map(|index| format!("/missing/preview-{index}"))
                .collect::<Vec<_>>();
            for path in &paths {
                engine.db.execute(
                    "INSERT INTO cleanup_entries(category,path,identity)
                     VALUES ('untracked',?1,'snapshot'),('excluded_backup',?2,'snapshot')",
                    params![path, "/missing/other-category"],
                )?;
            }
            let page = engine.cleanup_preview(token, "untracked", 0, "")?;
            assert_eq!(page["paths"], json!(paths));
            assert_eq!(page["done"], true);
            let after = page["next"].as_i64().context("Expected page cursor")?;
            assert_eq!(
                engine.cleanup_preview(token, "untracked", after, "")?,
                json!({"paths": [], "next": after, "done": true})
            );
            assert!(engine.cleanup_preview(token, "protected", 0, "").is_err());
            assert!(engine.cleanup_preview(token, "untracked", -1, "").is_err());
            engine.plan_cleanup()?;
            assert!(engine.cleanup_preview(token, "untracked", 0, "").is_err());
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(temp)?;
        result
    }

    /// Match literal path text within the requested category across every page.
    #[test]
    fn cleanup_preview_search_pages_only_matching_paths() -> Result<()> {
        let temp = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let engine = Engine::open(&temp)?;
        let result = (|| -> Result<()> {
            let plan = engine.plan_cleanup()?;
            assert_eq!(plan["preview_search_available"], true);
            let token = plan["token"].as_str().context("Expected plan token")?;
            let paths = (0..PREVIEW_PAGE_SIZE + 2)
                .map(|index| format!("/keep/%_match-{index}"))
                .collect::<Vec<_>>();
            for path in &paths {
                engine.db.execute(
                    "INSERT INTO cleanup_entries(category,path,identity)
                     VALUES ('untracked','/keep/XYmatch','snapshot'),
                            ('excluded_backup',?1,'snapshot'),
                            ('untracked',?1,'snapshot')",
                    [path],
                )?;
            }
            let first = engine.cleanup_preview(token, "untracked", 0, "%_match")?;
            assert_eq!(first["paths"], json!(paths[..PREVIEW_PAGE_SIZE]));
            assert_eq!(first["total"], paths.len());
            assert_eq!(first["done"], false);
            let after = first["next"].as_i64().context("Expected page cursor")?;
            let last = engine.cleanup_preview(token, "untracked", after, "%_match")?;
            assert_eq!(last["paths"], json!(paths[PREVIEW_PAGE_SIZE..]));
            assert!(last.get("total").is_none());
            assert_eq!(last["done"], true);
            assert_eq!(
                engine.cleanup_preview(token, "untracked", 0, "%_MATCH")?,
                json!({"paths": [], "next": 0, "done": true, "total": 0})
            );
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(temp)?;
        result
    }

    /// Match canonical Unicode spellings while retaining the reviewed path's original bytes.
    #[test]
    fn cleanup_preview_matches_canonical_unicode_spellings() -> Result<()> {
        let temp = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let temp = files::system_alias(&temp);
        let engine = Engine::open(&temp.join("state"))?;
        let result = (|| -> Result<()> {
            let dropbox = temp.join("Dropbox");
            let namespace = PathBuf::from("Me\u{301}moire-ﬁ");
            let version = dropbox
                .join(&namespace)
                .join("Recovery")
                .join(Uuid::new_v4().to_string())
                .join(Uuid::new_v4().to_string());
            fs::create_dir_all(&version)?;
            engine.set(
                "environment",
                &Environment {
                    dropbox,
                    namespace,
                    provider: Default::default(),
                    requires_mount: false,
                },
            )?;

            let plan = engine.plan_cleanup()?;
            let token = plan["token"].as_str().context("Expected plan token")?;
            for query in ["Mémoire", "Me\u{301}moire"] {
                let page = engine.cleanup_preview(token, "untracked", 0, query)?;
                assert_eq!(page["paths"], json!([version]));
                assert_eq!(page["total"], 1);
            }
            for query in ["mémoire", "Mémoire-fi"] {
                let page = engine.cleanup_preview(token, "untracked", 0, query)?;
                assert_eq!(page["total"], 0);
            }
            let batch = engine.cleanup_batch(token, &["untracked".to_owned()], 0)?;
            assert_eq!(batch["paths"], json!([version]));
            Ok(())
        })();
        drop(engine);
        fs::remove_dir_all(temp)?;
        result
    }

    /// A pruned directory may disappear before enumeration, and aliases must stay untraversed.
    #[test]
    fn visits_metadata_before_descending() -> Result<()> {
        let temp = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let root = temp.join("root");
        let pruned = root.join("pruned");
        let deep = (0..16).fold(root.clone(), |dir, _| dir.join("deep"));
        let result = (|| -> Result<()> {
            fs::create_dir_all(&deep)?;
            fs::write(deep.join("file"), b"deep contents")?;
            fs::create_dir(&pruned)?;
            fs::write(pruned.join("unseen"), b"pruned contents")?;
            symlink(temp.join("moved"), root.join("alias"))?;
            let mut found_deep = false;
            let mut found_alias = false;
            files::visit_metadata_tree(&root, files::DirectoryOrder::Native, |path, metadata| {
                if path == pruned {
                    assert!(metadata.is_dir());
                    fs::rename(path, temp.join("moved"))?;
                    return Ok(false);
                }
                found_deep |= path == deep.join("file");
                found_alias |= metadata.is_symlink();
                assert!(path.file_name().is_none_or(|name| name != "unseen"));
                Ok(true)
            })?;
            assert!(found_deep && found_alias);
            Ok(())
        })();
        let _ = fs::remove_dir_all(temp);
        result
    }
}
