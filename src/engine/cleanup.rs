//! Recovery inventory and local database maintenance.

use super::{Conflict, Engine, Mode, files};
use anyhow::{Context, Result, ensure};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use uuid::Uuid;
use walkdir::WalkDir;

impl Engine {
    /// List Recovery versions without opening file contents or following symbolic links.
    pub(super) fn scan_cleanup(&self, include_excluded: bool) -> Result<Value> {
        let mut versions = Vec::new();
        let mut skipped_offline = false;
        if self.get::<super::Environment>("environment")?.is_some() {
            let root = self.cleanup_root()?;
            let items = self.items()?;
            let conflicts = self.cleanup_conflicts()?;
            let mut query = self
                .db
                .prepare("SELECT source FROM recovery_sources WHERE version=?1")?;
            for item in directories(&root, &mut skipped_offline)? {
                let managed = items
                    .iter()
                    .find(|managed| item.file_name() == managed.item.id.as_str());
                let rules = managed
                    .map(|managed| Self::exclusions(&managed.item))
                    .transpose()?;
                for version in directories(&item.path(), &mut skipped_offline)? {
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
                    let (local_bytes, incomplete) = allocated_size(&path)?;
                    let names: Vec<_> = if offline(&info) {
                        Vec::new()
                    } else {
                        fs::read_dir(&path)?
                            .take(3)
                            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
                            .collect::<io::Result<_>>()?
                    };
                    versions.push(json!({
                        "path": path, "identity": identity(&info), "modified": info.mtime(),
                        "item": managed.map(|managed| &managed.item.name),
                        "source": source, "excluded": excluded, "names": names,
                        "local_bytes": local_bytes, "incomplete": incomplete,
                        "protected": conflicts.iter().any(|conflict| conflict.starts_with(&path))
                    }));
                }
            }
            if include_excluded {
                for managed in items.iter().filter(|managed| {
                    managed.item.mode == Mode::Backup && !managed.item.exclusions.is_empty()
                }) {
                    let (_, destination) = self.paths(managed)?;
                    let Some(info) = existing_metadata(&destination)? else {
                        continue;
                    };
                    if !info.is_dir() {
                        continue;
                    }
                    let rules = Self::exclusions(&managed.item)?;
                    let mut walk = WalkDir::new(&destination).into_iter();
                    while let Some(entry) = walk.next() {
                        let entry = entry?;
                        let info = entry.metadata()?;
                        let relative = entry.path().strip_prefix(&destination)?;
                        if entry.depth() > 0 && rules.is_match(relative) {
                            if info.is_dir() {
                                walk.skip_current_dir();
                            }
                            if !info.is_symlink() {
                                let (local_bytes, incomplete) = allocated_size(entry.path())?;
                                versions.push(json!({
                                    "path": entry.path(), "source": relative, "item": managed.item.name,
                                    "modified": info.mtime(), "identity": identity(&info),
                                    "local_bytes": local_bytes, "incomplete": incomplete,
                                    "excluded": true, "managed_backup": true
                                }));
                            }
                        } else if info.is_dir() && offline(&info) {
                            skipped_offline = true;
                            walk.skip_current_dir();
                        }
                    }
                }
            }
        }
        versions.sort_by_key(|version| std::cmp::Reverse(version["modified"].as_i64()));
        Ok(
            json!({"versions": versions, "skipped_offline": skipped_offline, "database": self.cleanup_database_size()?}),
        )
    }

    /// Record the original relative path for newly preserved backup copies.
    pub(super) fn recover_backup_entry(
        &self,
        id: &str,
        destination: &Path,
        source: &Path,
        digest: &str,
    ) -> Result<()> {
        let copy = self.recover_entry(id, &destination.join(source), digest)?;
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
        let path = files::checked(path)?;
        let root = self.cleanup_root()?;
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            identity(&metadata) == reviewed_identity,
            "This entry changed. Scan again before moving it to Trash."
        );
        if let Ok(relative) = path.strip_prefix(root) {
            ensure!(
                metadata.is_dir() && relative.iter().count() == 2 && relative.iter().all(is_uuid),
                "Select an individual Recovery version."
            );
            ensure!(
                !self
                    .cleanup_conflicts()?
                    .iter()
                    .any(|conflict| conflict.starts_with(&path)),
                "Resolve the conflict before removing its Recovery copy."
            );
        } else {
            let mut eligible = false;
            for managed in self
                .items()?
                .iter()
                .filter(|managed| managed.item.mode == Mode::Backup)
            {
                let (_, destination) = self.paths(managed)?;
                if let Ok(relative) = path.strip_prefix(destination) {
                    let rules = Self::exclusions(&managed.item)?;
                    eligible = !relative.as_os_str().is_empty()
                        && relative
                            .ancestors()
                            .any(|part| !part.as_os_str().is_empty() && rules.is_match(part));
                    if eligible {
                        break;
                    }
                }
            }
            ensure!(
                eligible,
                "This entry no longer matches an exclusion on a backup item."
            );
        }
        Ok(json!(path))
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
    fn cleanup_conflicts(&self) -> Result<Vec<PathBuf>> {
        let mut query = self.db.prepare("SELECT data FROM conflicts")?;
        query
            .query_map([], |row| row.get::<_, String>(0))?
            .map(|row| files::checked(&serde_json::from_str::<Conflict>(&row?)?.preserved))
            .collect()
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

/// List Recovery directories and treat missing or evicted parents as empty.
fn directories(path: &Path, skipped_offline: &mut bool) -> Result<Vec<fs::DirEntry>> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| offline(&metadata)) {
        *skipped_offline = true;
        return Ok(Vec::new());
    }
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut directories = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() && is_uuid(&entry.file_name()) {
            directories.push(entry);
        }
    }
    Ok(directories)
}

/// Check the directory naming scheme used for managed Recovery.
fn is_uuid(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| Uuid::parse_str(name).is_ok())
}

/// Count allocated blocks and skip contents of online-only directories.
fn allocated_size(path: &Path) -> Result<(u64, bool)> {
    let mut walk = WalkDir::new(path).into_iter();
    let mut bytes = 0_u64;
    let mut incomplete = false;
    while let Some(entry) = walk.next() {
        let entry = entry?;
        let metadata = entry.metadata()?;
        if entry.file_type().is_dir() && offline(&metadata) {
            incomplete = true;
            walk.skip_current_dir();
        }
        bytes = bytes.saturating_add(metadata.blocks().saturating_mul(512));
    }
    Ok((bytes, incomplete))
}

/// Identify the directory and current metadata revision.
fn identity(metadata: &fs::Metadata) -> String {
    format!(
        "{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.ctime(),
        metadata.ctime_nsec()
    )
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
