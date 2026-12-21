//! Dedicated non-hot-path watcher for layered user configuration
//! (`--base-config` layers and writable top `config.ctmt`).
//!
//! - Linux: single `inotify` instance watching the containing directory (or
//!   nearest existing ancestor) of every layer file (via `rustix`, zero `unsafe`)
//!   with a non-blocking wake pipe for instant shutdown, so editor
//!   atomic-rename saves and files created after startup are observed.
//! - Windows: `ReadDirectoryChangesW` per unique layer file (via
//!   `omniput-backend-windows::WindowsConfigWatcher`), serialized across layers.
//! - Burst writes/renames are debounced (50 ms) before parsing, merging, and
//!   validating all layers off the input hot path.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use omniput_config::{ConfigError, MergedUserConfig, load_layered_user_config};

use crate::DaemonLogger;

pub(crate) enum ConfigWatchEvent {
    ConfigWatched {
        changed_path: Option<PathBuf>,
        write_seq: u64,
        result: Box<Result<MergedUserConfig, ConfigError>>,
    },
    RulesWatched {
        changed_path: Option<PathBuf>,
        write_seq: u64,
    },
    WorkerFatal {
        worker: &'static str,
        detail: String,
    },
}

pub(crate) type ConfigWatchSink = Arc<dyn Fn(ConfigWatchEvent) -> bool + Send + Sync>;

type WatchChangeCallback = Arc<dyn Fn(Option<PathBuf>) -> bool + Send + Sync>;

pub(crate) struct ConfigWatcherHandle {
    shutdown: Arc<AtomicBool>,
    wake: Box<dyn Fn() + Send + Sync>,
    threads: Vec<JoinHandle<()>>,
}

impl ConfigWatcherHandle {
    pub(crate) fn spawn(
        base_paths: Vec<PathBuf>,
        top_path: Option<PathBuf>,
        sink: ConfigWatchSink,
        write_seq: Arc<AtomicU64>,
        logger: DaemonLogger,
    ) -> std::io::Result<Self> {
        let watch_paths = collect_unique_watch_paths(&base_paths, top_path.as_deref());
        if watch_paths.is_empty() {
            return Ok(Self::noop());
        }
        let sink_cb = Arc::clone(&sink);
        let on_change: WatchChangeCallback = Arc::new(move |changed_path| {
            reload_and_send(
                &base_paths,
                top_path.as_deref(),
                changed_path,
                &write_seq,
                &sink_cb,
            )
        });
        spawn_platform_watcher(
            watch_paths,
            "omniput-core-config",
            on_change,
            sink,
            logger,
        )
    }

    pub(crate) fn spawn_rules(
        rule_paths: Vec<PathBuf>,
        sink: ConfigWatchSink,
        write_seq: Arc<AtomicU64>,
        logger: DaemonLogger,
    ) -> std::io::Result<Self> {
        let watch_paths = collect_unique_watch_paths(&rule_paths, None);
        if watch_paths.is_empty() {
            return Ok(Self::noop());
        }
        let sink_cb = Arc::clone(&sink);
        let on_change: WatchChangeCallback = Arc::new(move |changed_path| {
            let seq = write_seq.load(Ordering::Acquire);
            if (seq & 1) != 0 {
                // Concurrent IPC rule write in flight; ignore transient change.
                return true;
            }
            (sink_cb)(ConfigWatchEvent::RulesWatched {
                changed_path,
                write_seq: seq,
            })
        });
        spawn_platform_watcher(
            watch_paths,
            "omniput-core-rules",
            on_change,
            sink,
            logger,
        )
    }

    fn noop() -> Self {
        Self {
            shutdown: Arc::new(AtomicBool::new(false)),
            wake: Box::new(|| {}),
            threads: Vec::new(),
        }
    }

    pub(crate) fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        (self.wake)();
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for ConfigWatcherHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn collect_unique_watch_paths(base_paths: &[PathBuf], top_path: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for p in base_paths.iter().map(PathBuf::as_path).chain(top_path) {
        if seen.insert(p.to_path_buf()) {
            out.push(p.to_path_buf());
        }
    }
    out
}

fn reload_and_send(
    base_paths: &[PathBuf],
    top_path: Option<&Path>,
    changed_path: Option<PathBuf>,
    write_seq: &AtomicU64,
    sink: &ConfigWatchSink,
) -> bool {
    let seq_before = write_seq.load(Ordering::Acquire);
    let result: Result<MergedUserConfig, ConfigError> =
        load_layered_user_config(base_paths, top_path);
    let seq_after = write_seq.load(Ordering::Acquire);
    if (seq_before & 1) != 0 || seq_before != seq_after {
        // Concurrent IPC config write in flight; its write notification will
        // trigger a clean reload on the new even generation.
        return true;
    }
    (sink)(ConfigWatchEvent::ConfigWatched {
        changed_path,
        write_seq: seq_after,
        result: Box::new(result),
    })
}

struct WatcherPanicGuard {
    shutdown: Arc<AtomicBool>,
    sink: ConfigWatchSink,
    worker: &'static str,
    disarmed: bool,
}

impl Drop for WatcherPanicGuard {
    fn drop(&mut self) {
        if !self.disarmed && !self.shutdown.load(Ordering::Acquire) {
            let detail = if thread::panicking() {
                "config watcher thread panicked".to_string()
            } else {
                "config watcher thread exited unexpectedly".to_string()
            };
            let _ = (self.sink)(ConfigWatchEvent::WorkerFatal {
                worker: self.worker,
                detail,
            });
        }
    }
}

#[cfg(target_os = "linux")]
fn spawn_platform_watcher(
    watch_paths: Vec<PathBuf>,
    thread_name: &'static str,
    on_change: WatchChangeCallback,
    sink: ConfigWatchSink,
    _logger: DaemonLogger,
) -> std::io::Result<ConfigWatcherHandle> {
    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};
    use std::mem::MaybeUninit;
    use std::os::fd::{AsFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    use rustix::event::{PollFd, PollFlags, Timespec};
    use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
    use rustix::io::{Errno, read, write};
    use rustix::pipe::{PipeFlags, pipe_with};

    const DEBOUNCE: Duration = Duration::from_millis(50);

    fn nearest_existing_dir(dir: &Path) -> PathBuf {
        let mut cur = dir;
        loop {
            if cur.is_dir() {
                return cur.to_path_buf();
            }
            match cur.parent() {
                Some(p) if !p.as_os_str().is_empty() => cur = p,
                _ => return PathBuf::from("."),
            }
        }
    }

    struct WatchTarget {
        path: PathBuf,
        target_dir: PathBuf,
        target_name: OsString,
        watched_dir: Option<PathBuf>,
        watched_wd: Option<i32>,
    }

    let mut targets = Vec::with_capacity(watch_paths.len());
    for p in watch_paths {
        let target_dir = p
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let Some(target_name) = p.file_name().map(OsStr::to_os_string) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("watched path `{}` must end with a file name", p.display()),
            ));
        };
        targets.push(WatchTarget {
            path: p,
            target_dir,
            target_name,
            watched_dir: None,
            watched_wd: None,
        });
    }

    let (wake_rx, wake_tx) =
        pipe_with(PipeFlags::NONBLOCK | PipeFlags::CLOEXEC).map_err(std::io::Error::from)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_t = Arc::clone(&shutdown);
    let sink_guard = Arc::clone(&sink);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<std::io::Result<()>>(1);

    let thread = thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(move || {
            let mut panic_guard = WatcherPanicGuard {
                shutdown: Arc::clone(&shutdown_t),
                sink: sink_guard,
                worker: thread_name,
                disarmed: false,
            };
            let inot = match inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC) {
                Ok(fd) => fd,
                Err(err) => {
                    panic_guard.disarmed = true;
                    let _ = ready_tx.send(Err(std::io::Error::from(err)));
                    return;
                }
            };

            let sync_watches = |inot_fd: &OwnedFd,
                                targets: &mut [WatchTarget],
                                dir_to_wd: &mut HashMap<PathBuf, i32>,
                                force_rearm: bool|
             -> std::io::Result<()> {
                if force_rearm {
                    for wd in dir_to_wd.values() {
                        let _ = inotify::remove_watch(inot_fd, *wd);
                    }
                    dir_to_wd.clear();
                    for t in targets.iter_mut() {
                        t.watched_dir = None;
                        t.watched_wd = None;
                    }
                }

                // Compute desired directory and flags per unique directory.
                let mut desired_flags: HashMap<PathBuf, WatchFlags> = HashMap::new();
                let mut target_desired: Vec<PathBuf> = Vec::with_capacity(targets.len());
                for t in targets.iter() {
                    let desired = nearest_existing_dir(&t.target_dir);
                    let flags = if desired == t.target_dir {
                        WatchFlags::CLOSE_WRITE
                            | WatchFlags::MOVED_TO
                            | WatchFlags::CREATE
                            | WatchFlags::MODIFY
                            | WatchFlags::DELETE
                            | WatchFlags::MOVED_FROM
                            | WatchFlags::DELETE_SELF
                            | WatchFlags::MOVE_SELF
                    } else {
                        WatchFlags::CREATE
                            | WatchFlags::MOVED_TO
                            | WatchFlags::DELETE_SELF
                            | WatchFlags::MOVE_SELF
                    };
                    desired_flags
                        .entry(desired.clone())
                        .and_modify(|existing| *existing |= flags)
                        .or_insert(flags);
                    target_desired.push(desired);
                }

                // Remove watches for directories no longer needed.
                let stale_dirs: Vec<PathBuf> = dir_to_wd
                    .keys()
                    .filter(|d| !desired_flags.contains_key(*d))
                    .cloned()
                    .collect();
                for dir in stale_dirs {
                    if let Some(wd) = dir_to_wd.remove(&dir) {
                        let _ = inotify::remove_watch(inot_fd, wd);
                    }
                }

                // Add/update watches for all desired directories.
                for (dir, flags) in &desired_flags {
                    let wd =
                        inotify::add_watch(inot_fd, dir, *flags).map_err(std::io::Error::from)?;
                    dir_to_wd.insert(dir.clone(), wd);
                }

                for (t, desired) in targets.iter_mut().zip(target_desired) {
                    t.watched_wd = dir_to_wd.get(&desired).copied();
                    t.watched_dir = Some(desired);
                }
                Ok(())
            };

            let mut dir_to_wd: HashMap<PathBuf, i32> = HashMap::new();
            if let Err(err) = sync_watches(&inot, &mut targets, &mut dir_to_wd, false) {
                panic_guard.disarmed = true;
                let _ = ready_tx.send(Err(err));
                return;
            }
            let _ = ready_tx.send(Ok(()));

            let mut buf = [MaybeUninit::<u8>::uninit(); 4096];
            let mut wake_drain = [0u8; 64];
            let mut debounce_deadline: Option<Instant> = None;
            let mut pending_changed: Option<PathBuf> = None;

            while !shutdown_t.load(Ordering::Acquire) {
                let timeout = debounce_deadline
                    .map(|dl| dl.saturating_duration_since(Instant::now()))
                    .and_then(|d| Timespec::try_from(d).ok());

                let mut fds = [
                    PollFd::new(&inot, PollFlags::IN | PollFlags::ERR),
                    PollFd::new(&wake_rx, PollFlags::IN),
                ];
                let ready = match rustix::event::poll(&mut fds, timeout.as_ref()) {
                    Ok(n) => n,
                    Err(Errno::INTR) => continue,
                    Err(err) => {
                        panic_guard.disarmed = true;
                        let _ = (sink)(ConfigWatchEvent::WorkerFatal {
                            worker: thread_name,
                            detail: format!("inotify poll failed: {err}"),
                        });
                        break;
                    }
                };

                if shutdown_t.load(Ordering::Acquire) {
                    break;
                }

                if ready == 0 {
                    // Debounce window elapsed: invoke change callback.
                    debounce_deadline = None;
                    let changed = pending_changed.take();
                    if !(on_change)(changed) {
                        break;
                    }
                    continue;
                }

                if fds[1].revents().contains(PollFlags::IN) {
                    let _ = read(&wake_rx, &mut wake_drain);
                    if shutdown_t.load(Ordering::Acquire) {
                        break;
                    }
                }

                let mut need_rearm = false;
                let mut reader = inotify::Reader::new(inot.as_fd(), &mut buf);
                loop {
                    match reader.next() {
                        Ok(ev) => {
                            let flags = ev.events();
                            if flags.intersects(
                                ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF | ReadFlags::IGNORED,
                            ) {
                                need_rearm = true;
                            }
                            let wd = ev.wd();
                            let ev_name = ev.file_name().map(|n| n.to_bytes());
                            for t in &targets {
                                if t.watched_wd != Some(wd)
                                    && !flags.contains(ReadFlags::QUEUE_OVERFLOW)
                                {
                                    continue;
                                }
                                let watching_target_dir =
                                    t.watched_dir.as_deref() == Some(t.target_dir.as_path());
                                if watching_target_dir {
                                    let name_matches =
                                        ev_name.is_some_and(|n| n == t.target_name.as_bytes());
                                    if name_matches
                                        || flags.intersects(
                                            ReadFlags::QUEUE_OVERFLOW
                                                | ReadFlags::DELETE_SELF
                                                | ReadFlags::MOVE_SELF,
                                        )
                                    {
                                        pending_changed = Some(t.path.clone());
                                        debounce_deadline = Some(Instant::now() + DEBOUNCE);
                                    }
                                } else if t.target_dir.is_dir() {
                                    need_rearm = true;
                                    if t.path.exists() {
                                        pending_changed = Some(t.path.clone());
                                        debounce_deadline = Some(Instant::now() + DEBOUNCE);
                                    }
                                }
                            }
                        }
                        Err(Errno::AGAIN) => break,
                        Err(_) => break,
                    }
                }
                if need_rearm {
                    let was_target_dirs: Vec<bool> = targets
                        .iter()
                        .map(|t| t.watched_dir.as_deref() == Some(t.target_dir.as_path()))
                        .collect();
                    if sync_watches(&inot, &mut targets, &mut dir_to_wd, true).is_err() {
                        panic_guard.disarmed = true;
                        let _ = (sink)(ConfigWatchEvent::WorkerFatal {
                            worker: thread_name,
                            detail: "failed to re-arm config inotify watches".to_string(),
                        });
                        break;
                    }
                    for (t, was_target) in targets.iter().zip(was_target_dirs) {
                        if !was_target
                            && t.watched_dir.as_deref() == Some(t.target_dir.as_path())
                            && t.path.exists()
                        {
                            pending_changed = Some(t.path.clone());
                            debounce_deadline = Some(Instant::now() + DEBOUNCE);
                        }
                    }
                }
            }
            panic_guard.disarmed = true;
        })?;

    match ready_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            let _ = thread.join();
            return Err(err);
        }
        Err(_) => {
            let _ = thread.join();
            return Err(std::io::Error::other(
                "config watcher thread exited during startup",
            ));
        }
    }

    let wake_fd = Arc::new(wake_tx);
    let wake = Box::new(move || {
        let _ = write(&*wake_fd, &[1u8]);
    });

    Ok(ConfigWatcherHandle {
        shutdown,
        wake,
        threads: vec![thread],
    })
}

#[cfg(target_os = "windows")]
fn spawn_platform_watcher(
    watch_paths: Vec<PathBuf>,
    thread_name: &'static str,
    on_change: WatchChangeCallback,
    sink: ConfigWatchSink,
    logger: DaemonLogger,
) -> std::io::Result<ConfigWatcherHandle> {
    use std::sync::Mutex;

    use omniput_backend_windows::{WindowsConfigWatcher, WindowsConfigWatcherWaker};

    let shutdown = Arc::new(AtomicBool::new(false));
    let reload_lock = Arc::new(Mutex::new(()));

    let mut wakers: Vec<WindowsConfigWatcherWaker> = Vec::with_capacity(watch_paths.len());
    let mut threads: Vec<JoinHandle<()>> = Vec::with_capacity(watch_paths.len());

    for (idx, watch_path) in watch_paths.into_iter().enumerate() {
        let shutdown_t = Arc::clone(&shutdown);
        let reload_lock_t = Arc::clone(&reload_lock);
        let on_change_t = Arc::clone(&on_change);
        let sink_t = Arc::clone(&sink);
        let logger_t = logger.clone();
        let (ready_tx, ready_rx) =
            mpsc::sync_channel::<std::io::Result<WindowsConfigWatcherWaker>>(1);

        let thread = thread::Builder::new()
            .name(format!("{thread_name}-{idx}"))
            .spawn(move || {
                let mut panic_guard = WatcherPanicGuard {
                    shutdown: Arc::clone(&shutdown_t),
                    sink: Arc::clone(&sink_t),
                    worker: thread_name,
                    disarmed: false,
                };
                let mut watcher = match WindowsConfigWatcher::new(watch_path.clone()) {
                    Ok(w) => w,
                    Err(err) => {
                        panic_guard.disarmed = true;
                        let _ = ready_tx.send(Err(std::io::Error::other(err.to_string())));
                        return;
                    }
                };
                let waker = watcher.waker();
                let _ = ready_tx.send(Ok(waker));

                while !shutdown_t.load(Ordering::Acquire) {
                    match watcher.wait_for_change() {
                        Ok(true) => {
                            if shutdown_t.load(Ordering::Acquire) {
                                break;
                            }
                            let _guard = reload_lock_t.lock().unwrap();
                            if !(on_change_t)(Some(watch_path.clone())) {
                                break;
                            }
                        }
                        Ok(false) => break,
                        Err(err) => {
                            logger_t.log(&format!("omniput-core: {thread_name} stopped: {err}"));
                            if !shutdown_t.load(Ordering::Acquire) {
                                panic_guard.disarmed = true;
                                let _ = (sink_t)(ConfigWatchEvent::WorkerFatal {
                                    worker: thread_name,
                                    detail: err.to_string(),
                                });
                            }
                            break;
                        }
                    }
                }
                panic_guard.disarmed = true;
            })?;

        match ready_rx.recv() {
            Ok(Ok(w)) => {
                wakers.push(w);
                threads.push(thread);
            }
            Ok(Err(err)) => {
                shutdown.store(true, Ordering::Release);
                for w in &wakers {
                    w.wake();
                }
                let _ = thread.join();
                for h in threads {
                    let _ = h.join();
                }
                return Err(err);
            }
            Err(_) => {
                shutdown.store(true, Ordering::Release);
                for w in &wakers {
                    w.wake();
                }
                let _ = thread.join();
                for h in threads {
                    let _ = h.join();
                }
                return Err(std::io::Error::other(
                    "config watcher thread exited during startup",
                ));
            }
        }
    }

    let wake = Box::new(move || {
        for w in &wakers {
            w.wake();
        }
    });

    Ok(ConfigWatcherHandle {
        shutdown,
        wake,
        threads,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn spawn_platform_watcher(
    _watch_paths: Vec<PathBuf>,
    _thread_name: &'static str,
    _on_change: WatchChangeCallback,
    _sink: ConfigWatchSink,
    _logger: DaemonLogger,
) -> std::io::Result<ConfigWatcherHandle> {
    Ok(ConfigWatcherHandle::noop())
}
