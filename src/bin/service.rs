//! Background process and local socket endpoint.

use anyhow::{Context, Result};
use dropboxmate::{
    Action,
    engine::{Engine, Work},
    protocol::{MAX_REQUEST_BYTES, Request, Response, check_request_size, state_dir},
};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher, event::ModifyKind};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, TrySendError},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Read and dispatch one bounded request.
fn serve(
    engine: &mut Engine,
    mut stream: UnixStream,
    cleanup: &mpsc::SyncSender<(Request, UnixStream)>,
    next_watch: &mut Duration,
) -> Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    stream.set_write_timeout(Some(Duration::from_millis(500)))?;
    let mut line = Vec::new();
    BufReader::new(&stream)
        .take(MAX_REQUEST_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if let Err(error) = check_request_size(line.len()) {
        return write_response(&mut stream, Err(error));
    }
    match serde_json::from_slice::<Request>(&line) {
        Ok(
            request @ (Request::PlanCleanup
            | Request::CleanupPreview { .. }
            | Request::CleanupBatch { .. }),
        ) => {
            match cleanup.try_send((request, stream)) {
                Ok(()) => Ok(()),
                Err(TrySendError::Full((_, mut stream))) =>
                    write_response(&mut stream, Err(anyhow::anyhow!("Cleanup is busy. Try again after the scan finishes."))),
                Err(TrySendError::Disconnected((_, mut stream))) =>
                    write_response(&mut stream, Err(anyhow::anyhow!("Cleanup is unavailable. Restart DropBoxMate to try again."))),
            }
        }
        Ok(request) => {
            let changes_watches = matches!(
                request,
                Request::Add { .. }
                    | Request::Enable { .. }
                    | Request::Queue { action: Action::Reconcile, .. }
            );
            let result = engine.request(request);
            if changes_watches && result.is_ok() {
                // Arm local watches before dispatching a new item's first copy.
                *next_watch = (*next_watch).min(watch_time()?);
            }
            write_response(&mut stream, result)
        }
        Err(error) => write_response(&mut stream, Err(error.into())),
    }
}

/// Send the structured result to the requesting client.
fn write_response(stream: &mut UnixStream, result: Result<serde_json::Value>) -> Result<()> {
    let response = match result {
        Ok(data) => Response { data, error: None },
        Err(error) => Response {
            data: serde_json::Value::Null,
            error: Some(format!("{error:#}")),
        },
    };
    let mut message = serde_json::to_vec(&response)?;
    message.push(b'\n');
    stream.write_all(&message)?;
    Ok(())
}

/// Read a monotonic clock that keeps advancing while this Mac is asleep.
fn watch_time() -> Result<Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime receives a valid, writable timespec.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut time) } != 0 {
        return Err(std::io::Error::last_os_error()).context("Could not read the watcher clock");
    }
    Ok(Duration::new(time.tv_sec as u64, time.tv_nsec as u32))
}

/// Identify staging names without treating user files with the same prefix as temporary.
fn is_staging_entry(path: &Path) -> bool {
    let Some(name) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(".dropboxmate-"))
    else {
        return false;
    };
    let is_id = |value| uuid::Uuid::parse_str(value).is_ok();
    if let Some(id) = name.strip_suffix(".tmp") {
        return is_id(id);
    }
    if let Some(ids) = name.strip_prefix("unmanage-") {
        return ids
            .rsplit_once('-')
            .is_some_and(|(item, job)| is_id(item) && job.parse::<i64>().is_ok_and(|id| id > 0));
    }
    if let Some(ids) = name.strip_prefix("unlink-") {
        return ids
            .split_at_checked(ids.len().saturating_sub(37))
            .and_then(|(item, suffix)| suffix.strip_prefix('-').map(|stage| (item, stage)))
            .is_some_and(|(item, stage)| is_id(item) && is_id(stage));
    }
    ["archive-", "link-", "original-", "restore-"]
        .iter()
        .filter_map(|prefix| name.strip_prefix(prefix))
        .any(is_id)
}

type WatchRoots = BTreeMap<PathBuf, (u64, u64)>;

/// Observe Dropbox folder moves independently of the managed-item watches.
struct ProviderWatch {
    root: PathBuf,
    parent: (u64, u64),
    changed: Arc<AtomicBool>,
    _watcher: RecommendedWatcher,
}

impl ProviderWatch {
    /// Watch the parent and flag renames of the configured Dropbox entry.
    fn start(root: PathBuf, parent_identity: (u64, u64)) -> notify::Result<Self> {
        let parent = root
            .parent()
            .ok_or_else(|| notify::Error::generic("Dropbox has no parent directory"))?;
        let target = root.clone();
        let changed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&changed);
        let mut watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            if let Ok(event) = result
                && matches!(event.kind, EventKind::Modify(ModifyKind::Name(_)))
                && event.paths.contains(&target)
            {
                flag.store(true, Ordering::Relaxed);
            }
        })?;
        watcher.watch(parent, RecursiveMode::NonRecursive)?;
        Ok(Self {
            root,
            parent: parent_identity,
            changed,
            _watcher: watcher,
        })
    }
}

/// Replace registrations as a batch, keeping the previous stream until the new one starts.
fn refresh_watcher<W: Watcher>(
    create: impl FnOnce() -> notify::Result<W>,
    roots: &WatchRoots,
    watched: &mut WatchRoots,
    watcher: &mut W,
) -> notify::Result<()> {
    if roots == watched {
        return Ok(());
    }
    let mut replacement = create()?;
    let mut registrations = replacement.paths_mut();
    let active = roots
        .iter()
        .filter(|(path, _)| registrations.add(path, RecursiveMode::Recursive).is_ok())
        .map(|(path, identity)| (path.clone(), *identity))
        .collect::<WatchRoots>();
    if active == *watched {
        return Ok(());
    }
    // A single-path unwatch in FSEvents can remove case-distinct siblings.
    registrations.commit()?;
    *watcher = replacement;
    *watched = active;
    Ok(())
}

/// Run the singleton background service.
fn main() -> Result<()> {
    let state = state_dir();
    fs::create_dir_all(&state)?;
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
    let socket = state.join("service.sock");
    let _lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.join("service.lock"))?;
    _lock
        .try_lock()
        .context("DropBoxMate's service is already running")?;
    if socket.exists() {
        fs::remove_file(&socket)?;
    }
    let mut engine = Engine::open(&state)?;
    let (cleanup, cleanup_requests) = mpsc::sync_channel::<(Request, UnixStream)>(1);
    let mut cleanup_engine = engine.worker()?;
    thread::spawn(move || {
        while let Ok((request, mut stream)) = cleanup_requests.recv() {
            if let Err(error) = write_response(&mut stream, cleanup_engine.request(request)) {
                eprintln!("{error:#}");
            }
        }
    });
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let (tx, rx) = mpsc::sync_channel(512);
    let overflow = Arc::new(AtomicBool::new(false));
    let create_watcher = || {
        let tx = tx.clone();
        let flag = overflow.clone();
        notify::recommended_watcher(move |event: notify::Result<Event>| {
            if matches!(tx.try_send(event), Err(TrySendError::Full(_))) {
                flag.store(true, Ordering::Relaxed);
            }
        })
    };
    let mut watcher = create_watcher()?;
    let mut provider_watch: Option<ProviderWatch> = None;
    let mut schedule_floor = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    engine.schedule(schedule_floor, true)?;
    let (complete, completed) = mpsc::sync_channel(4);
    let mut workers = Vec::new();
    let mut idle = BTreeSet::new();
    for index in 0..4 {
        let (dispatch, work) = mpsc::sync_channel::<Work>(1);
        let complete = complete.clone();
        let worker = engine.worker()?;
        thread::spawn(move || {
            while let Ok(job) = work.recv() {
                if let Err(error) = worker.execute(job) {
                    eprintln!("{error:#}");
                }
                if complete.send(index).is_err() {
                    break;
                }
            }
        });
        workers.push(dispatch);
        idle.insert(index);
    }
    let mut watched = WatchRoots::new();
    let mut watch_coverage = BTreeMap::new();
    let mut watch_roots_unavailable = false;
    let mut unavailable_items = BTreeSet::new();
    let mut events = BTreeSet::<PathBuf>::new();
    let mut structural_changes = BTreeSet::<PathBuf>::new();
    let mut next_watch = watch_time()?;
    let mut last_event = Instant::now();
    let mut burst_started = Instant::now();
    let mut next_configuration_review = Instant::now();
    loop {
        if events.is_empty() {
            burst_started = Instant::now();
        }
        while let Ok((stream, _)) = listener.accept() {
            if let Err(error) = serve(&mut engine, stream, &cleanup, &mut next_watch) {
                eprintln!("{error:#}");
            }
        }
        let watch_now = watch_time()?;
        if watch_now >= next_watch {
            if watch_now.saturating_sub(next_watch) > Duration::from_secs(5) {
                events.extend(watched.keys().cloned());
                schedule_floor = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            }
            if let Err(error) = engine.schedule(schedule_floor, false) {
                eprintln!("{error:#}");
            }
            if let Ok(item_roots) = engine.watch_roots() {
                let mut paths = BTreeMap::new();
                let mut currently_unavailable = BTreeSet::new();
                for (id, roots) in item_roots {
                    if let Some(roots) = roots {
                        if unavailable_items.contains(&id) {
                            events.extend(
                                roots.source.iter().chain(&roots.sync_destination).cloned(),
                            );
                        }
                        if let Some(source) = roots.source {
                            paths.insert(source, true);
                        }
                        if let Some(destination) = roots.sync_destination {
                            paths.entry(destination).or_insert(false);
                        }
                    } else {
                        currently_unavailable.insert(id);
                    }
                }
                unavailable_items = currently_unavailable;
                let provider = engine
                    .configured_dropbox()
                    .ok()
                    .flatten()
                    .filter(|_| !paths.is_empty())
                    .and_then(|root| {
                        let parent = root.parent()?.metadata().ok()?;
                        Some((root, (parent.dev(), parent.ino())))
                    });
                let current = provider_watch
                    .as_ref()
                    .map(|watch| (&watch.root, watch.parent));
                if provider.as_ref().map(|(root, parent)| (root, *parent)) != current {
                    provider_watch = provider.and_then(|(root, parent)| {
                        ProviderWatch::start(root, parent)
                            .inspect_err(|error| eprintln!("Could not watch the Dropbox parent: {error}"))
                            .ok()
                    });
                }
                let mut roots = BTreeMap::new();
                let paths = paths
                    .into_iter()
                    .filter_map(|(path, is_source)| {
                        let metadata = path.metadata().ok();
                        let present = metadata.is_some();
                        let (watch, root) = if metadata.as_ref().is_some_and(|entry| entry.is_dir())
                        {
                            (path.clone(), metadata)
                        } else {
                            let watch = path.parent()?.to_path_buf();
                            let root = watch.metadata().ok();
                            (watch, root)
                        };
                        if let Some(root) = root {
                            roots.insert(watch.clone(), (root.dev(), root.ino()));
                        }
                        Some((path, (watch, present, is_source)))
                    })
                    .collect::<BTreeMap<_, _>>();
                // A replacement directory can appear at the same path between polls.
                if let Err(error) =
                    refresh_watcher(create_watcher, &roots, &mut watched, &mut watcher)
                {
                    eprintln!("Could not refresh filesystem watches: {error}");
                }
                watch_coverage.retain(|path, _| paths.contains_key(path));
                for (path, (watch, present, is_source)) in paths {
                    // Remember an absent source on startup, including when its parent volume is missing.
                    // A new sync destination can wait for the first reconciliation to create it.
                    if !present && !is_source && !watch_coverage.contains_key(&path) {
                        continue;
                    }
                    let covered = watched
                        .get(&watch)
                        .copied()
                        .filter(|identity| present && roots.get(&watch) == Some(identity));
                    let previous = watch_coverage.insert(path.clone(), covered);
                    // Dropbox can be unavailable when the service first starts and has no coverage yet.
                    if covered.is_some()
                        && (watch_roots_unavailable
                            || previous.is_some_and(|identity| identity != covered))
                    {
                        events.insert(path);
                    }
                }
                watch_roots_unavailable = false;
            } else {
                watch_roots_unavailable = true;
                watch_coverage
                    .values_mut()
                    .for_each(|covered| *covered = None);
            }
            next_watch = watch_time()? + Duration::from_secs(2);
        }
        for event in rx.try_iter().take(512) {
            match event {
                Ok(event) if !event.need_rescan() => {
                    if event.kind.is_access() {
                        continue;
                    }
                    let paths = event
                        .paths
                        .into_iter()
                        .filter(|path| !is_staging_entry(path));
                    // A rename may report just one of the paths and cross an exclusion boundary.
                    if matches!(
                        event.kind,
                        EventKind::Modify(
                            ModifyKind::Name(_) | ModifyKind::Any | ModifyKind::Other
                        ) | EventKind::Any
                            | EventKind::Other
                    ) {
                        structural_changes.extend(paths.clone());
                    }
                    events.extend(paths);
                }
                _ => events.extend(watched.keys().cloned()),
            }
            last_event = Instant::now();
        }
        if overflow.swap(false, Ordering::Relaxed) {
            events.extend(watched.keys().cloned());
        }
        if let Some(provider) = &provider_watch
            && provider.changed.swap(false, Ordering::Relaxed)
            && provider.root.is_dir()
        {
            // Dropbox can return between polls after changes at any managed location.
            events.extend(
                watch_coverage
                    .iter()
                    .filter(|(_, covered)| covered.is_some())
                    .map(|(path, _)| path.clone()),
            );
            last_event = Instant::now();
        }
        if !events.is_empty()
            && (last_event.elapsed() > Duration::from_millis(650)
                || burst_started.elapsed() > Duration::from_secs(5))
        {
            let paths = std::mem::take(&mut events).into_iter().collect::<Vec<_>>();
            let structural_changes = std::mem::take(&mut structural_changes);
            if let Err(error) = engine.changed(&paths, &structural_changes) {
                eprintln!("{error:#}");
            }
        }
        idle.extend(completed.try_iter());
        if idle.len() == workers.len() && Instant::now() >= next_configuration_review {
            if let Err(error) = engine.reconcile_portable_branches() {
                eprintln!("{error:#}");
            }
            next_configuration_review = Instant::now() + Duration::from_secs(5);
        }
        while workers.len() - idle.len() < engine.concurrency()? {
            let Some(index) = idle.first().copied() else {
                break;
            };
            let Some(job) = engine.claim()? else {
                break;
            };
            idle.remove(&index);
            workers[index].send(job)?;
        }
        thread::sleep(Duration::from_millis(60));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Return the limit in a structured reply to clients that send requests directly.
    #[test]
    fn oversized_wire_request_gets_structured_error() -> Result<()> {
        let state =
            Path::new("/private/tmp").join(format!("dropboxmate-unit-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let mut engine = Engine::open(&state)?;
            let (mut client, stream) = UnixStream::pair()?;
            let sender = thread::spawn(move || -> Result<Response> {
                let mut request = br#"{"command":"status"}"#.to_vec();
                request.resize(MAX_REQUEST_BYTES, b' ');
                request.push(b'\n');
                client.write_all(&request)?;
                Ok(serde_json::from_reader(client)?)
            });
            let (cleanup, _requests) = mpsc::sync_channel(1);
            let mut next_watch = Duration::ZERO;
            serve(&mut engine, stream, &cleanup, &mut next_watch)?;
            let response = sender.join().expect("request sender panicked")?;
            assert!(response.data.is_null());
            assert!(
                response
                    .error
                    .is_some_and(|error| error.contains("size limit"))
            );
            Ok(())
        })();
        fs::remove_dir_all(state)?;
        result
    }

    /// Keep ignoring transfers while watching ordinary files with a similar name.
    #[test]
    fn staging_patterns_preserve_user_filenames() {
        let item = "3b599a9d-2520-4383-8408-de462e1da29c";
        let stage = "c506a945-322b-4743-8cbc-bae5baf14bf0";
        for name in [
            format!(".dropboxmate-{stage}.tmp"),
            format!(".dropboxmate-archive-{item}"),
            format!(".dropboxmate-link-{item}"),
            format!(".dropboxmate-original-{item}"),
            format!(".dropboxmate-restore-{stage}"),
            format!(".dropboxmate-unlink-{item}-{stage}"),
            format!(".dropboxmate-unmanage-{item}-8"),
        ] {
            assert!(is_staging_entry(Path::new(&name)), "{name}");
        }
        for name in [
            ".dropboxmate-notes".to_owned(),
            ".dropboxmate-original-draft".to_owned(),
            ".dropboxmate-unlink-回復".to_owned(),
            ".dropboxmate-custom.tmp".to_owned(),
            format!(".dropboxmate-archive-{item}.pdf"),
            format!(".dropboxmate-unlink-other-{stage}"),
            ".dropboxmate-unmanage-notes-8".to_owned(),
        ] {
            assert!(!is_staging_entry(Path::new(&name)), "{name}");
        }
    }
}
