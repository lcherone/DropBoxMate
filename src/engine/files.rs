//! Filesystem primitives used by the operation engine.

use anyhow::{Context, Result, bail, ensure};
use globset::GlobSet;
use serde::Serialize;
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::fd::AsRawFd,
    os::unix::{ffi::OsStrExt, fs::MetadataExt, process::CommandExt},
    path::{Component, Path, PathBuf},
    process::Command,
    time::Duration,
};
use uuid::Uuid;
use walkdir::WalkDir;

/// Ensure a path cannot leave its containing directory.
pub fn relative(path: &Path) -> Result<()> {
    ensure!(
        !path.as_os_str().is_empty()
            && path.components().all(|c| matches!(c, Component::Normal(_))),
        "Expected a nonempty relative path: {}",
        path.display()
    );
    Ok(())
}

/// Use the canonical spelling of macOS system directory aliases.
pub fn system_alias(path: &Path) -> PathBuf {
    for alias in ["/tmp", "/var", "/etc"] {
        if let Ok(rest) = path.strip_prefix(alias) {
            return Path::new("/private")
                .join(alias.trim_start_matches('/'))
                .join(rest);
        }
    }
    path.to_owned()
}

/// Resolve the existing prefix for comparisons without following a symlink at its end.
/// Validate the original path before using it for file operations.
pub fn path_with_disk_spelling(path: &Path) -> Option<(PathBuf, bool)> {
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if metadata.is_symlink() => return None,
            Ok(_) => {
                let suffix = path.strip_prefix(ancestor).ok()?;
                let canonical = ancestor.canonicalize().ok()?;
                if suffix.as_os_str().is_empty() {
                    return Some((canonical, true));
                }
                return Some((canonical.join(suffix), false));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    None
}

/// Identify the alias rejected while checking an operation path.
#[derive(Debug)]
pub(super) struct SymbolicLink(pub PathBuf);

impl std::fmt::Display for SymbolicLink {
    /// Name the component that prevented the path from being used.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Symbolic link: {}", self.0.display())
    }
}

impl std::error::Error for SymbolicLink {}

/// Resolve a path lexically and reject aliases along every existing component.
pub fn checked(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute(),
        "Expected an absolute path: {}",
        path.display()
    );
    let path = system_alias(path);
    let mut current = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir => continue,
            Component::Normal(part) => current.push(part),
            _ => bail!("Invalid path: {}", path.display()),
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.is_symlink() => return Err(SymbolicLink(current).into()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(current)
}

/// Check the existing backup destination for type and name collisions before transferring files.
pub(super) fn check_backup_destination(
    destination: &Path,
    incoming: &BTreeMap<PathBuf, String>,
    existing: &BTreeMap<PathBuf, String>,
    mut checkpoint: impl FnMut() -> Result<()>,
) -> Result<()> {
    if existing.is_empty() {
        return Ok(());
    }
    for (key, digest) in incoming {
        checkpoint()?;
        match existing.get(key) {
            Some(previous) if (digest == "directory") != (previous == "directory") => {
                let path = if key.as_os_str().is_empty() {
                    destination.to_path_buf()
                } else {
                    destination.join(key)
                };
                return Err(backup_type_collision(&path, digest == "directory"));
            }
            None => require_destination_spelling(destination, key)?,
            Some(_) => {}
        }
    }
    Ok(())
}

/// Check for nested file and folder collisions before replacing the original link.
pub(super) fn check_linked_archive_destination(
    source: &Path,
    destination: &Path,
    excludes: &GlobSet,
    mut checkpoint: impl FnMut() -> Result<()>,
) -> Result<()> {
    let source = checked(source)?;
    let destination = checked(destination)?;
    visit_tree(&source, 0, DirectoryOrder::Native, &mut |entry| {
        checkpoint()?;
        let key = entry.strip_prefix(&source)?;
        if !key.as_os_str().is_empty() && excludes.is_match(key) {
            return Ok(false);
        }
        let target = if key.as_os_str().is_empty() {
            destination.clone()
        } else {
            destination.join(key)
        };
        let target_metadata = match fs::symlink_metadata(&target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let source_metadata = fs::symlink_metadata(entry)?;
        ensure!(
            source_metadata.is_file() || source_metadata.is_dir(),
            "Unsupported file: {}",
            entry.display()
        );
        ensure!(
            target_metadata.is_file() || target_metadata.is_dir(),
            "Unsupported file: {}",
            target.display()
        );
        available(&source_metadata, entry)?;
        available(&target_metadata, &target)?;
        if source_metadata.is_dir() != target_metadata.is_dir() {
            return Err(backup_type_collision(&target, source_metadata.is_dir()));
        }
        Ok(source_metadata.is_dir())
    })
}

/// Explain how to preserve an existing Dropbox entry before retrying a backup.
fn backup_type_collision(path: &Path, source_is_directory: bool) -> anyhow::Error {
    let (source_kind, dropbox_kind) = if source_is_directory {
        ("folder", "file")
    } else {
        ("file", "folder")
    };
    anyhow::anyhow!(
        "The source has a {source_kind} at this path. A {dropbox_kind} occupies the \
         Dropbox destination at {}. Move the Dropbox copy to a safe location outside \
         managed storage in Finder before retrying.",
        path.display()
    )
}

/// Require an existing destination entry to use the spelling of the incoming relative path.
pub(super) fn require_destination_spelling(destination: &Path, key: &Path) -> Result<()> {
    let candidate = destination.join(key);
    if fs::symlink_metadata(&candidate).is_ok()
        && let Some((root, true)) = path_with_disk_spelling(destination)
        && let Some((actual, true)) = path_with_disk_spelling(&candidate)
        && let Ok(spelling) = actual.strip_prefix(&root)
        && spelling != key
    {
        bail!(
            "“{}” and “{}” refer to the same entry in {}. Use a distinct name before retrying.",
            key.display(),
            spelling.display(),
            destination.display()
        );
    }
    Ok(())
}

/// Identify a stable filesystem entry without opening its contents.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Fingerprint {
    volume: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Fingerprint {
    /// Determine whether this change could share a coarse timestamp with a later write.
    fn coarse_change_since(&self, since: impl FnOnce() -> u64) -> bool {
        self.changed.1 == 0 && u64::try_from(self.changed.0).is_ok_and(|changed| changed >= since())
    }
}

thread_local! {
    static HASH_CACHE: RefCell<HashMap<PathBuf, (Fingerprint, String)>> = RefCell::default();
}

fn fingerprint(metadata: &fs::Metadata) -> Fingerprint {
    Fingerprint {
        volume: metadata.dev(),
        inode: metadata.ino(),
        size: metadata.len(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    }
}

fn available(metadata: &fs::Metadata, path: &Path) -> Result<()> {
    use std::os::macos::fs::MetadataExt;
    ensure!(
        metadata.st_flags() & 0x4000_0000 == 0,
        "File is offline: {}",
        path.display()
    );
    Ok(())
}

/// Reuse a digest when the inventory metadata still matches its cached fingerprint.
fn inventory_hash(
    path: &Path,
    metadata: &fs::Metadata,
    checkpoint: &mut impl FnMut() -> Result<()>,
) -> Result<(String, Fingerprint)> {
    available(metadata, path)?;
    ensure!(
        metadata.is_file() && !metadata.is_symlink(),
        "Unsupported file: {}",
        path.display()
    );
    let current = fingerprint(metadata);
    // A write can keep the same fingerprint within one coarse filesystem clock tick.
    if current.coarse_change_since(super::now) {
        HASH_CACHE.with_borrow_mut(|cache| cache.remove(path));
        return hash_with_fingerprint(path, checkpoint);
    }
    let cached = HASH_CACHE.with_borrow(|cache| {
        cache
            .get(path)
            .filter(|(previous, _)| *previous == current)
            .map(|(_, digest)| digest.clone())
    });
    if let Some(digest) = cached {
        return Ok((digest, current));
    }
    let (digest, observed) = hash_with_fingerprint(path, checkpoint)?;
    if !observed.coarse_change_since(super::now) {
        HASH_CACHE.with_borrow_mut(|cache| {
            if cache.len() >= 100_000 {
                cache.clear();
            }
            cache.insert(path.to_owned(), (observed.clone(), digest.clone()));
        });
    }
    Ok((digest, observed))
}

/// Estimate logical size and file count without opening file contents.
pub fn logical_size(path: &Path) -> Result<(u64, u64)> {
    let path = checked(path)?;
    WalkDir::new(path)
        .into_iter()
        .try_fold((0_u64, 0_u64), |(bytes, files), entry| {
            let entry = entry?;
            if !entry.file_type().is_file() {
                return Ok((bytes, files));
            }
            Ok((
                bytes.saturating_add(entry.metadata()?.len()),
                files.saturating_add(1),
            ))
        })
}

/// Count eligible source files without opening their contents or excluded directories.
pub(super) fn source_size(path: &Path, excludes: &GlobSet) -> Result<(u64, u64)> {
    let root = checked(path)?;
    let (mut bytes, mut count) = (0_u64, 0_u64);
    visit_tree(&root, 0, DirectoryOrder::Native, &mut |entry| {
        let relative = entry.strip_prefix(&root)?;
        if !relative.as_os_str().is_empty() && excludes.is_match(relative) {
            return Ok(false);
        }
        let metadata = fs::symlink_metadata(entry)?;
        if metadata.is_dir() {
            available(&metadata, entry)?;
            return Ok(true);
        }
        if metadata.is_file() {
            bytes = bytes.saturating_add(metadata.len());
            count = count.saturating_add(1);
        }
        Ok(false)
    })?;
    Ok((bytes, count))
}

/// Compare an existing directory's device with its parent's device.
pub(super) fn is_mount_boundary(path: &Path, metadata: &fs::Metadata) -> Result<bool> {
    let parent = path.parent().context("Dropbox folder has no parent")?;
    Ok(metadata.dev() != fs::metadata(parent)?.dev())
}

/// Report free bytes on the volume that would hold a destination.
pub fn free_bytes(path: &Path) -> Result<u64> {
    let ancestor = path
        .ancestors()
        .find(|path| path.exists())
        .context("Storage volume is unavailable")?;
    volume_free_bytes(ancestor)
}

/// Read the available bytes on an existing path's volume without checking any parent.
pub(super) fn volume_free_bytes(path: &Path) -> Result<u64> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    let mut output = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // The path is NUL-terminated and statvfs initializes the result on success.
    if unsafe { libc::statvfs(name.as_ptr(), output.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let output = unsafe { output.assume_init() };
    Ok(u64::from(output.f_bavail).saturating_mul(output.f_frsize))
}

/// Read a stable content digest while allowing metadata-only File Provider updates.
#[cfg(test)]
pub fn hash(path: &Path) -> Result<String> {
    hash_with_checkpoint(path, &mut || Ok(()))
}

/// Capture a small online file's fingerprint when its content matches the given digest.
pub(super) fn verify_small_file(path: &Path, expected: &str) -> Result<Option<Fingerprint>> {
    use std::os::unix::fs::OpenOptionsExt;

    const LIMIT: u64 = 64 * 1024;
    let path = checked(path)?;
    let observed = fs::symlink_metadata(&path)?;
    if !observed.is_file() || observed.len() > LIMIT {
        return Ok(None);
    }
    available(&observed, &path)?;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    let mut volume = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // The descriptor is live and Darwin fills the structure on success.
    if unsafe { libc::fstatfs(file.as_raw_fd(), volume.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let volume = unsafe { volume.assume_init() };
    // A coarse filesystem clock could hide a quick same-size edit with a restored mtime.
    if !volume
        .f_fstypename
        .iter()
        .take(5)
        .map(|&byte| byte as u8)
        .eq(b"apfs\0".iter().copied())
    {
        return Ok(None);
    }
    let before = fingerprint(&observed);
    if fingerprint(&file.metadata()?) != before {
        return Ok(None);
    }
    let mut digest = blake3::Hasher::new();
    let read = io::copy(&mut (&mut file).take(LIMIT + 1), &mut digest)?;
    let after = fingerprint(&fs::symlink_metadata(&path)?);
    Ok(
        (read == before.size && before == after && digest.finalize().to_hex().as_str() == expected)
            .then_some(before),
    )
}

/// Confirm the exact spelling and fingerprint without reading file contents.
pub(super) fn matches_fingerprint(path: &Path, expected: &Fingerprint) -> bool {
    path_with_disk_spelling(path).is_some_and(|(actual, exact)| exact && actual == path)
        && matches_entry_fingerprint(path, expected)
}

/// Confirm that a previously verified file still has the same identity and metadata.
pub(super) fn matches_entry_fingerprint(path: &Path, expected: &Fingerprint) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.is_file()
            && available(&metadata, path).is_ok()
            && fingerprint(&metadata) == *expected
    })
}

/// Check job control between bounded reads while verifying a file digest.
pub(super) fn hash_with_checkpoint(
    path: &Path,
    checkpoint: &mut impl FnMut() -> Result<()>,
) -> Result<String> {
    hash_with_fingerprint(path, checkpoint).map(|(digest, _)| digest)
}

/// Return the digest and metadata observed after verifying the file contents.
pub(super) fn hash_with_fingerprint(
    path: &Path,
    checkpoint: &mut impl FnMut() -> Result<()>,
) -> Result<(String, Fingerprint)> {
    use std::os::unix::fs::OpenOptionsExt;
    const READ_CHUNK_BYTES: u64 = 8 * 1024 * 1024;
    let mut previous = None;
    for _ in 0..3 {
        let observed = fs::symlink_metadata(path)?;
        ensure!(
            observed.is_file() && !observed.is_symlink(),
            "Unsupported file: {}",
            path.display()
        );
        available(&observed, path)?;
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        let before = fingerprint(&file.metadata()?);
        ensure!(
            (before.volume, before.inode) == (observed.dev(), observed.ino()),
            "File was replaced while opening: {}",
            path.display()
        );
        let mut digest = blake3::Hasher::new();
        loop {
            let read = io::copy(&mut (&mut file).take(READ_CHUNK_BYTES), &mut digest)?;
            checkpoint()?;
            if read < READ_CHUNK_BYTES {
                break;
            }
        }
        let after = fingerprint(&fs::symlink_metadata(path)?);
        ensure!(
            (before.volume, before.inode, before.size, before.modified)
                == (after.volume, after.inode, after.size, after.modified),
            "File changed while reading: {}",
            path.display()
        );
        let digest = digest.finalize().to_hex().to_string();
        if let Some(previous) = &previous {
            ensure!(
                previous == &digest,
                "File content changed while reading: {}",
                path.display()
            );
            return Ok((digest, after));
        }
        if before.changed == after.changed {
            return Ok((digest, after));
        }
        // File Provider can set extended attributes on a newly created file during verification.
        previous = Some(digest);
    }
    bail!("Unable to verify a stable file: {}", path.display())
}

/// Inventory supported files and directories by relative path.
pub fn scan(root: &Path, excludes: &GlobSet) -> Result<BTreeMap<PathBuf, String>> {
    scan_with_checkpoint(root, excludes, || Ok(()))
}

/// Inventory a tree while checking job control during traversal and hashing.
pub fn scan_with_checkpoint(
    root: &Path,
    excludes: &GlobSet,
    checkpoint: impl FnMut() -> Result<()>,
) -> Result<BTreeMap<PathBuf, String>> {
    scan_scoped_with_checkpoint(root, Path::new(""), excludes, checkpoint)
}

/// Check an entry and its ancestors against the managed item's exclusion rules.
pub(super) fn excluded_path(path: &Path, excludes: &GlobSet) -> bool {
    path.ancestors()
        .any(|path| !path.as_os_str().is_empty() && excludes.is_match(path))
}

/// Inventory a subtree while applying exclusion patterns from the managed root.
pub(super) fn scan_scoped_with_checkpoint(
    root: &Path,
    prefix: &Path,
    excludes: &GlobSet,
    checkpoint: impl FnMut() -> Result<()>,
) -> Result<BTreeMap<PathBuf, String>> {
    scan_entries(root, prefix, excludes, checkpoint, |_, _| {})
}

/// Content and the filesystem entries observed while verifying that content.
pub(super) struct VerifiedInventory {
    pub(super) contents: BTreeMap<PathBuf, String>,
    fingerprints: BTreeMap<PathBuf, Fingerprint>,
    started: u64,
}

impl VerifiedInventory {
    /// Recheck a verification before release, reading content only for ambiguous timestamps.
    pub(super) fn confirm(
        &self,
        root: &Path,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        checked(root)?;
        let mut count = 0;
        visit_metadata_tree(root, DirectoryOrder::Native, |entry, metadata| {
            checkpoint()?;
            available(metadata, entry)?;
            let relative = entry.strip_prefix(root)?;
            let expected = self.contents.get(relative).with_context(|| {
                format!("Unexpected entry after verification: {}", entry.display())
            })?;
            let actual = fingerprint(metadata);
            let same_kind = if expected == "directory" {
                metadata.is_dir()
            } else {
                metadata.is_file()
            };
            ensure!(
                same_kind && self.fingerprints.get(relative) == Some(&actual),
                "Entry changed after verification: {}",
                entry.display()
            );
            if metadata.is_file() && actual.coarse_change_since(|| self.started) {
                let (digest, checked) = hash_with_fingerprint(entry, &mut checkpoint)?;
                ensure!(
                    &digest == expected && checked == actual,
                    "File changed after verification: {}",
                    entry.display()
                );
            }
            count += 1;
            Ok(true)
        })?;
        ensure!(
            count == self.fingerprints.len(),
            "Entries changed after verification"
        );
        Ok(())
    }
}

/// Verify an entire tree and retain the identity of each entry for a later release check.
pub(super) fn scan_verified(
    root: &Path,
    checkpoint: impl FnMut() -> Result<()>,
) -> Result<VerifiedInventory> {
    let started = super::now();
    let mut fingerprints = BTreeMap::new();
    let contents = scan_entries(
        root,
        Path::new(""),
        &GlobSet::empty(),
        checkpoint,
        |path, observed| {
            fingerprints.insert(path.to_owned(), observed);
        },
    )?;
    Ok(VerifiedInventory {
        contents,
        fingerprints,
        started,
    })
}

/// Build an inventory and report the exact metadata observed for each entry.
fn scan_entries(
    root: &Path,
    prefix: &Path,
    excludes: &GlobSet,
    mut checkpoint: impl FnMut() -> Result<()>,
    mut record: impl FnMut(&Path, Fingerprint),
) -> Result<BTreeMap<PathBuf, String>> {
    checked(root)?;
    let mut entries = BTreeMap::new();
    if excluded_path(prefix, excludes) {
        return Ok(entries);
    }
    visit_tree(root, 0, DirectoryOrder::Native, &mut |entry| {
        let relative = entry.strip_prefix(root)?;
        if !relative.as_os_str().is_empty() {
            let excluded = if prefix.as_os_str().is_empty() {
                excludes.is_match(relative)
            } else {
                excludes.is_match(prefix.join(relative))
            };
            if excluded {
                return Ok(false);
            }
        }
        checkpoint()?;
        let metadata = fs::symlink_metadata(entry)?;
        let (value, observed) = if metadata.is_dir() {
            available(&metadata, entry)?;
            ("directory".to_string(), fingerprint(&metadata))
        } else {
            inventory_hash(entry, &metadata, &mut checkpoint)?
        };
        record(relative, observed);
        entries.insert(relative.to_owned(), value);
        Ok(metadata.is_dir())
    })?;
    Ok(entries)
}

/// An entry that needs attention before a regular backup.
#[derive(Serialize)]
pub struct SourceIssue {
    pub path: String,
    pub reason: String,
    pub archivable: bool,
    pub excludable: bool,
}

/// Choose streaming filesystem order or sorted sibling names.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DirectoryOrder {
    Native,
    ByName,
}

/// Visit an entry's metadata before opening it as a directory.
pub(super) fn visit_metadata_tree(
    path: &Path,
    order: DirectoryOrder,
    mut visit: impl FnMut(&Path, &fs::Metadata) -> Result<bool>,
) -> Result<()> {
    visit_tree(path, 0, order, &mut |entry| {
        let metadata = fs::symlink_metadata(entry)?;
        Ok(visit(entry, &metadata)? && metadata.is_dir())
    })
}

/// Descend after the visitor agrees to enumerate the directory.
fn visit_tree(
    path: &Path,
    depth: usize,
    order: DirectoryOrder,
    visit: &mut impl FnMut(&Path) -> Result<bool>,
) -> Result<()> {
    const MAX_OPEN_DIRECTORIES: usize = 10;
    if !visit(path)? {
        return Ok(());
    }
    let children = fs::read_dir(path).with_context(|| format!("Could not read {}", path.display()))?;
    if order == DirectoryOrder::Native && depth + 1 < MAX_OPEN_DIRECTORIES {
        for child in children {
            visit_tree(&child?.path(), depth + 1, order, visit)?;
        }
    } else {
        // Close deep directory streams before descending to cap open handles.
        let mut children = children
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()?;
        if order == DirectoryOrder::ByName {
            children.sort_unstable();
        }
        for child in children {
            visit_tree(&child, depth + 1, order, visit)?;
        }
    }
    Ok(())
}

/// Inspect source metadata without following links or opening file contents.
pub fn review_source(
    root: &Path,
    excludes: &GlobSet,
    mut visit: impl FnMut(&Path, &fs::Metadata, Option<&str>) -> Result<()>,
) -> Result<()> {
    checked(root)?;
    visit_tree(root, 0, DirectoryOrder::ByName, &mut |entry| {
        let path = entry.strip_prefix(root)?;
        if !path.as_os_str().is_empty() && excludes.is_match(path) {
            return Ok(false);
        }
        let metadata = fs::symlink_metadata(entry)?;
        let issue = if available(&metadata, entry).is_err() {
            Some("Offline file or folder")
        } else if path.to_str().is_none() {
            Some("File name is not valid UTF-8")
        } else if metadata.is_symlink() {
            Some("Symbolic link")
        } else if !metadata.is_file() && !metadata.is_dir() {
            Some("Unsupported file type")
        } else {
            None
        };
        visit(path, &metadata, issue)?;
        Ok(issue.is_none() && metadata.is_dir())
    })
}

const TEMPORARY_RESERVE_ERROR: &str =
    "Insufficient temporary disk space above the configured reserve";
const COMPRESSION_METADATA_ALLOWANCE: u64 = 64 * 1024;

/// Available bytes for temporary files once the user's reserve has been set aside.
fn compression_budget(path: &Path, reserve: u64) -> Result<Option<u64>> {
    if reserve == 0 {
        return Ok(None);
    }
    Ok(Some(
        free_bytes(path)?
            .checked_sub(reserve)
            .context(TEMPORARY_RESERVE_ERROR)?,
    ))
}

/// Limit writes by the archive subprocess even during the interval between checkpoints.
fn limit_archive_size(command: &mut Command, bytes: u64) {
    // SAFETY: The child hook uses only getrlimit and setrlimit before exec.
    unsafe {
        command.pre_exec(move || {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) != 0 {
                return Err(io::Error::last_os_error());
            }
            limit.rlim_cur = limit.rlim_cur.min(bytes);
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Create a gzip-compressed tar from the reviewed entries, preserving links as links.
pub fn compress(
    root: &Path,
    excludes: &GlobSet,
    stage: &Path,
    reserve: u64,
    mut checkpoint: impl FnMut() -> Result<()>,
) -> Result<()> {
    let started = super::now();
    // Filesystem allocation and local job updates may also write to the staging volume.
    let write_floor = if reserve > 0 {
        reserve.saturating_add(COMPRESSION_METADATA_ALLOWANCE)
    } else {
        0
    };
    let parent = root.parent().context("Source has no parent directory")?;
    let name = root.file_name().context("Source has no file name")?;
    let list = stage.with_extension("entries");
    let mut entries_budget = compression_budget(&list, write_floor)?;
    let mut entries = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&list)?;
    let mut before = BTreeMap::new();
    review_source(root, excludes, |path, metadata, issue| {
        checkpoint()?;
        if let Some(reason) = issue {
            ensure!(
                reason == "Symbolic link",
                "{reason}: {}. Make it available or exclude it before archiving.",
                root.join(path).display()
            );
        }
        let observed = fingerprint(metadata);
        if observed.coarse_change_since(|| started) {
            let source = if path.as_os_str().is_empty() {
                root.to_owned()
            } else {
                root.join(path)
            };
            bail!(
                "{} changed too recently to verify this compressed backup on this volume. \
                 Wait a moment and retry.",
                source.display()
            );
        }
        let member = Path::new(".").join(name);
        let member = if path.as_os_str().is_empty() {
            member
        } else {
            member.join(path)
        };
        if let Some(remaining) = &mut entries_budget {
            *remaining = remaining
                .checked_sub(member.as_os_str().len() as u64 + 1)
                .context(TEMPORARY_RESERVE_ERROR)?;
        }
        entries.write_all(member.as_os_str().as_bytes())?;
        entries.write_all(b"\0")?;
        before.insert(path.to_owned(), observed);
        Ok(())
    })?;
    drop(entries);

    let output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(stage)?;
    let diagnostics = stage.with_extension("errors");
    let stderr = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&diagnostics)?;
    let mut command = Command::new("/usr/bin/tar");
    command
        .args(["-czf", "-", "--no-recursion", "--null", "-T", "-"])
        .current_dir(parent)
        .stdin(File::open(list)?)
        .stdout(output)
        .stderr(stderr);
    let archive_budget = compression_budget(stage, write_floor)?;
    if let Some(bytes) = archive_budget {
        ensure!(bytes > 0, TEMPORARY_RESERVE_ERROR);
        limit_archive_size(&mut command, bytes);
    }
    let mut tar = command.spawn()?;
    let result = loop {
        match tar.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                // Suspend compression while the shared job checkpoint waits for resume.
                unsafe { libc::kill(tar.id() as libc::pid_t, libc::SIGSTOP) };
                if let Err(error) =
                    checkpoint().and_then(|()| compression_budget(stage, reserve).map(|_| ()))
                {
                    break Err(error);
                }
                unsafe { libc::kill(tar.id() as libc::pid_t, libc::SIGCONT) };
                std::thread::sleep(Duration::from_millis(150));
            }
            Err(error) => break Err(error.into()),
        }
    };
    if result.is_err() {
        let _ = tar.kill();
        let _ = tar.wait();
    }
    let status = result?;
    if !status.success()
        && let Some(bytes) = archive_budget
    {
        ensure!(fs::metadata(stage)?.len() < bytes, TEMPORARY_RESERVE_ERROR);
    }
    compression_budget(stage, reserve)?;
    ensure!(
        status.success(),
        "Could not compress source: {}",
        fs::read_to_string(diagnostics).unwrap_or_default().trim()
    );

    review_source(root, excludes, |path, metadata, _| {
        checkpoint()?;
        ensure!(
            before.remove(path).as_ref() == Some(&fingerprint(metadata)),
            "Source changed while compressing: {}",
            root.join(path).display()
        );
        Ok(())
    })?;
    ensure!(
        before.is_empty(),
        "Source entries disappeared while compressing"
    );
    Ok(())
}

/// Publish a staged path atomically while refusing to overwrite an existing entry.
pub fn publish_new(staged: &Path, target: &Path) -> Result<()> {
    let source = CString::new(staged.as_os_str().as_bytes())?;
    let target = CString::new(target.as_os_str().as_bytes())?;
    // Both paths are NUL-terminated and live for the duration of renamex_np.
    if unsafe { libc::renamex_np(source.as_ptr(), target.as_ptr(), libc::RENAME_EXCL) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// Write a new file and atomically publish it within its parent directory.
pub fn atomic(path: &Path, write: impl FnOnce(&Path, &mut File) -> Result<()>) -> Result<()> {
    staged_write(path, false, write)
}

/// Write a new file and atomically publish it within its parent directory.
fn staged_write(
    path: &Path,
    exclusive: bool,
    write: impl FnOnce(&Path, &mut File) -> Result<()>,
) -> Result<()> {
    checked(path)?;
    let parent = path.parent().context("No parent directory")?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(".dropboxmate-{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    let result = write(&temp, &mut file).and_then(|()| {
        file.sync_all()?;
        if exclusive {
            publish_new(&temp, path)?;
        } else {
            fs::rename(&temp, path)?;
        }
        File::open(parent)?.sync_all()?;
        Ok(())
    });
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

struct CopyProgress<'a> {
    update: &'a mut dyn FnMut(u64) -> Result<()>,
    error: Option<anyhow::Error>,
}

extern "C" fn copy_progress(
    kind: libc::c_int,
    stage: libc::c_int,
    state: libc::copyfile_state_t,
    _: *const libc::c_char,
    _: *const libc::c_char,
    context: *mut libc::c_void,
) -> libc::c_int {
    if context.is_null() || kind != libc::COPYFILE_COPY_DATA || stage != libc::COPYFILE_PROGRESS {
        return libc::COPYFILE_CONTINUE;
    }
    // The synchronous copy holds a unique, valid callback context on its worker's stack.
    let progress = unsafe { &mut *context.cast::<CopyProgress<'_>>() };
    let mut bytes: libc::off_t = 0;
    // COPYFILE_STATE_COPIED writes one off_t to the supplied address.
    let result = unsafe {
        libc::copyfile_state_get(
            state,
            libc::COPYFILE_STATE_COPIED as u32,
            std::ptr::from_mut(&mut bytes).cast(),
        )
    };
    if result != 0 {
        return libc::COPYFILE_CONTINUE;
    }
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        (progress.update)(bytes.max(0) as u64)
    })) {
        Ok(Ok(())) => libc::COPYFILE_CONTINUE,
        result => {
            progress.error = Some(
                result
                    .ok()
                    .and_then(Result::err)
                    .unwrap_or_else(|| anyhow::anyhow!("Transfer callback failed")),
            );
            libc::COPYFILE_QUIT
        }
    }
}

/// Publish a verified copy only if the destination still matches its observed state.
pub fn copy(
    source: &Path,
    target: &Path,
    expected: &str,
    previous: Option<&str>,
    mut update: impl FnMut(u64) -> Result<()>,
    mut checkpoint: impl FnMut() -> Result<()>,
) -> Result<()> {
    let source = checked(source)?;
    let target = checked(target)?;
    if expected == "directory" {
        fs::create_dir_all(&target)?;
        return Ok(());
    }
    ensure!(
        previous != Some("directory"),
        "A directory occupies the file destination"
    );
    ensure!(
        free_bytes(&target)? >= fs::metadata(&source)?.len(),
        "Insufficient free space for {}",
        target.display()
    );
    staged_write(&target, previous.is_none(), |temp, output| {
        use std::os::unix::fs::OpenOptionsExt;
        let input = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&source)?;
        available(&input.metadata()?, &source)?;
        let flags = libc::COPYFILE_METADATA | libc::COPYFILE_DATA | libc::COPYFILE_DATA_SPARSE;
        let mut progress = CopyProgress {
            update: &mut update,
            error: None,
        };
        // A copy state owns the callback registration until fcopyfile returns.
        let state = unsafe { libc::copyfile_state_alloc() };
        ensure!(!state.is_null(), "Could not allocate file copy state");
        // The context and both descriptors stay alive throughout this synchronous operation.
        let status = unsafe {
            let callback = libc::copyfile_state_set(
                state,
                libc::COPYFILE_STATE_STATUS_CB as u32,
                copy_progress as *const libc::c_void,
            );
            let context = libc::copyfile_state_set(
                state,
                libc::COPYFILE_STATE_STATUS_CTX as u32,
                std::ptr::from_mut(&mut progress).cast(),
            );
            let result = if callback == 0 && context == 0 {
                libc::fcopyfile(input.as_raw_fd(), output.as_raw_fd(), state, flags)
            } else {
                -1
            };
            let error = (result != 0).then(io::Error::last_os_error);
            libc::copyfile_state_free(state);
            error
        };
        if let Some(error) = progress.error {
            return Err(error);
        }
        let copied = input.metadata()?.len();
        update(copied)?;
        if let Some(error) = status {
            return Err(error).with_context(|| format!("Copy failed: {}", source.display()));
        }
        ensure!(
            hash_with_checkpoint(temp, &mut checkpoint)? == expected
                && hash_with_checkpoint(&source, &mut checkpoint)? == expected,
            "Verification failed: {}",
            source.display()
        );
        if let Some(previous) = previous {
            ensure!(
                hash_with_checkpoint(&target, &mut checkpoint)? == previous,
                "Destination changed during transfer: {}",
                target.display()
            );
        }
        update(copied)
    })
}

/// Persist serialized data with atomic replacement.
pub fn json(path: &Path, data: &impl serde::Serialize) -> Result<()> {
    atomic(path, |_, file| {
        serde_json::to_writer_pretty(&mut *file, data)?;
        file.write_all(b"\n")?;
        Ok(())
    })
}

/// Persist a serialized file only at a new local path.
pub fn json_new(path: &Path, data: &impl serde::Serialize) -> Result<()> {
    staged_write(path, true, |_, file| {
        serde_json::to_writer_pretty(&mut *file, data)?;
        file.write_all(b"\n")?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ensure traversal and path aliases cannot bypass destination validation.
    #[test]
    fn confines_relative_paths() {
        assert!(relative(Path::new("photos/2026")).is_ok());
        assert!(relative(Path::new("../photos")).is_err());
        assert!(relative(Path::new("/photos")).is_err());
        assert!(relative(Path::new("")).is_err());
        assert_eq!(
            checked(Path::new("/tmp/dropboxmate")).unwrap(),
            Path::new("/private/tmp/dropboxmate")
        );
    }

    /// Ensure writes and target aliases are handled safely.
    #[test]
    fn verifies_content_and_rejects_aliases() -> Result<()> {
        let root = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        let result = (|| {
            let source = root.join("source");
            let target = root.join("target");
            let link = root.join("alias");
            fs::write(&source, "before")?;
            let original = scan(&source, &GlobSet::empty())?[Path::new("")].clone();
            fs::write(&source, "change")?;
            assert_ne!(original, scan(&source, &GlobSet::empty())?[Path::new("")]);
            assert!(copy(&source, &target, &original, None, |_| Ok(()), || Ok(())).is_err());
            assert!(!target.exists());
            copy(&source, &target, &hash(&source)?, None, |_| Ok(()), || Ok(()))?;
            assert_eq!(fs::read(&target)?, b"change");
            std::os::unix::fs::symlink(&target, &link)?;
            assert!(checked(&link).is_err());
            assert!(copy(&source, &link, &hash(&source)?, None, |_| Ok(()), || Ok(())).is_err());
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }

    /// Refuse an edit or a new entry after verifying the original tree.
    #[test]
    fn release_check_rejects_changed_contents() -> Result<()> {
        let root = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        let result = (|| {
            let file = root.join("file");
            fs::write(&file, b"before")?;
            let verified = scan_verified(&root, || Ok(()))?;
            verified.confirm(&root, || Ok(()))?;
            fs::write(&file, b"edited")?;
            assert!(verified.confirm(&root, || Ok(())).is_err());

            let verified = scan_verified(&root, || Ok(()))?;
            fs::write(root.join("new"), b"preserve")?;
            assert!(verified.confirm(&root, || Ok(())).is_err());
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }

    /// Inventory a deep tree while skipping excluded files and directory descendants.
    #[test]
    fn inventory_preserves_entries_around_excluded_directories() -> Result<()> {
        use globset::{Glob, GlobSetBuilder};

        let root = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        let result = (|| {
            let excludes = GlobSetBuilder::new()
                .add(Glob::new("**/blocked")?)
                .add(Glob::new("*.tmp")?)
                .build()?;
            let contents = b"included content";
            let mut expected = BTreeMap::from([(PathBuf::new(), "directory".into())]);
            let mut relative = PathBuf::new();
            for _ in 0..12 {
                relative.push("deep");
                let directory = root.join(&relative);
                fs::create_dir(&directory)?;
                fs::create_dir(directory.join("blocked"))?;
                std::os::unix::fs::symlink("/missing", directory.join("blocked/alias"))?;
                expected.insert(relative.clone(), "directory".into());
            }
            let included = relative.join("included");
            fs::write(root.join(&included), contents)?;
            fs::write(root.join("exclude.tmp"), b"excluded content")?;
            expected.insert(included, blake3::hash(contents).to_hex().to_string());
            assert_eq!(scan(&root, &excludes)?, expected);
            assert!(scan(&root, &GlobSet::empty()).is_err());
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }

    /// Compare incoming spellings using the destination volume's existing entries.
    #[test]
    fn inventory_spelling_detects_existing_aliases() -> Result<()> {
        let root = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        fs::create_dir_all(root.join("Documents"))?;
        let result = (|| {
            fs::write(root.join("Documents/Résumé.txt"), b"previous")?;
            let existing = scan(&root, &GlobSet::empty())?;
            let incoming = BTreeMap::from([(PathBuf::from("Documents/RÉSUMÉ.txt"), "new".into())]);
            let validation = check_backup_destination(&root, &incoming, &existing, || Ok(()));
            if root.join("Documents/RÉSUMÉ.txt").is_file() {
                assert!(validation.unwrap_err().to_string().contains("distinct name"));
                assert_eq!(fs::read(root.join("Documents/Résumé.txt"))?, b"previous");
            } else {
                validation?;
            }
            let incoming = BTreeMap::from([(PathBuf::from("Documents/Another.txt"), "new".into())]);
            check_backup_destination(&root, &incoming, &existing, || Ok(()))
        })();
        fs::remove_dir_all(root)?;
        result
    }

    /// Prune excluded or absent archive destinations before inspecting source descendants.
    #[test]
    fn linked_archive_preflight_prunes_unmatched_subtrees() -> Result<()> {
        use globset::{Glob, GlobSetBuilder};
        use std::os::unix::fs::symlink;

        let root = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let result = (|| {
            let source = root.join("source");
            let target = root.join("target");
            fs::create_dir_all(source.join("excluded"))?;
            fs::create_dir(source.join("absent"))?;
            fs::create_dir(&target)?;
            fs::write(target.join("excluded"), b"retained archive file")?;
            symlink("missing", source.join("absent/unreadable"))?;
            let excludes = GlobSetBuilder::new().add(Glob::new("excluded")?).build()?;
            check_linked_archive_destination(&source, &target, &excludes, || Ok(()))?;

            let alias = root.join("alias");
            symlink(source, &alias)?;
            let error = check_linked_archive_destination(&alias, &target, &excludes, || Ok(()))
                .unwrap_err();
            assert!(error.downcast_ref::<SymbolicLink>().is_some());
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }

    /// Stop while hashing one file and allow a subsequent complete scan.
    #[test]
    fn inventory_checks_job_control_mid_file() -> Result<()> {
        let source = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        File::create(&source)?.set_len(10 * 1024 * 1024)?;
        let result = (|| {
            let mut checkpoints = 0;
            let interrupted = scan_with_checkpoint(&source, &GlobSet::empty(), || {
                checkpoints += 1;
                ensure!(checkpoints < 2, "Stop inventory");
                Ok(())
            });
            assert_eq!(interrupted.unwrap_err().to_string(), "Stop inventory");
            let files = scan(&source, &GlobSet::empty())?;
            assert_eq!(files.get(Path::new("")), Some(&hash(&source)?));
            Ok(())
        })();
        fs::remove_file(source)?;
        result
    }

    /// An interruption during content verification preserves the existing destination.
    #[test]
    fn interrupted_copy_verification_does_not_publish() -> Result<()> {
        let root = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        fs::create_dir(&root)?;
        let result = (|| {
            let source = root.join("source");
            let target = root.join("target");
            fs::write(&source, "replacement")?;
            fs::write(&target, "existing")?;
            let copied = copy(
                &source,
                &target,
                &hash(&source)?,
                Some(&hash(&target)?),
                |_| Ok(()),
                || bail!("Stop verification"),
            );
            assert_eq!(copied.unwrap_err().to_string(), "Stop verification");
            assert_eq!(fs::read(&target)?, b"existing");
            assert_eq!(fs::read_dir(&root)?.count(), 2);
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }

    /// Keep source diagnostics ordered while skipping an inaccessible excluded directory.
    #[test]
    fn reviews_source_in_name_order_without_opening_exclusions() -> Result<()> {
        use globset::{Glob, GlobSetBuilder};
        use std::os::unix::fs::PermissionsExt;

        let root = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let blocked = root.join("blocked");
        fs::create_dir_all(&blocked)?;
        fs::write(blocked.join("private"), "excluded content")?;
        fs::write(root.join("zeta"), "last")?;
        fs::create_dir(root.join("alpha"))?;
        fs::write(root.join("alpha/include"), "first")?;
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000))?;

        let result = (|| {
            let excludes = GlobSetBuilder::new().add(Glob::new("blocked")?).build()?;
            let mut visited = Vec::new();
            review_source(&root, &excludes, |name, _, issue| {
                assert!(issue.is_none());
                visited.push(name.to_owned());
                Ok(())
            })?;
            assert_eq!(
                visited,
                ["", "alpha", "alpha/include", "zeta"].map(PathBuf::from)
            );
            if fs::read_dir(&blocked).is_err() {
                assert!(review_source(&root, &GlobSet::empty(), |_, _, _| Ok(())).is_err());
            }
            Ok(())
        })();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700))?;
        fs::remove_dir_all(root)?;
        result
    }

    /// Ignore an excluded directory that disappears after its parent was enumerated.
    #[test]
    fn source_review_ignores_removed_exclusion() -> Result<()> {
        use globset::{Glob, GlobSetBuilder};

        let root = Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", Uuid::new_v4()));
        let volatile = root.join("volatile");
        fs::create_dir_all(&volatile)?;
        fs::write(root.join("alpha"), "included")?;
        let result = (|| {
            let excludes = GlobSetBuilder::new().add(Glob::new("volatile")?).build()?;
            let mut visited = Vec::new();
            review_source(&root, &excludes, |path, _, issue| {
                assert!(issue.is_none());
                if path == Path::new("alpha") {
                    fs::remove_dir(&volatile)?;
                }
                visited.push(path.to_owned());
                Ok(())
            })?;
            assert_eq!(visited, ["", "alpha"].map(PathBuf::from));
            Ok(())
        })();
        fs::remove_dir_all(root)?;
        result
    }
}
