//! Dedicated non-hot-path watcher for user-authored `config.ctmt`.
//!
//! - Linux: `inotify` on the containing directory (via `rustix`, zero `unsafe`)
//!   with a non-blocking wake pipe for instant shutdown, so editor
//!   atomic-rename saves and files created after startup are observed.
//! - Windows: `ReadDirectoryChangesW` on the containing directory (via
//!   `omniput-backend-windows::WindowsConfigWatcher`).
//! - Burst writes/renames are debounced (50 ms) before parsing and validating
//!   the whole file off the input hot path.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use omniput_config::{ConfigError, UserConfig};

use crate::daemon::CoreMsg;

pub(crate) struct ConfigWatcherHandle {
    shutdown: Arc<AtomicBool>,
    wake: Box<dyn Fn() + Send + Sync>,
    thread: Option<JoinHandle<()>>,
}

impl ConfigWatcherHandle {
    pub(crate) fn spawn(
        config_path: PathBuf,
        core_tx: mpsc::Sender<CoreMsg>,
    ) -> std::io::Result<Self> {
        spawn_platform_watcher(config_path, core_tx)
    }

    pub(crate) fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        (self.wake)();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ConfigWatcherHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn reload_and_send(config_path: &Path, core_tx: &mpsc::Sender<CoreMsg>) -> bool {
    let res: Result<Option<UserConfig>, ConfigError> = UserConfig::load_optional(config_path);
    core_tx.send(CoreMsg::ConfigWatched(res)).is_ok()
}

#[cfg(target_os = "linux")]
fn spawn_platform_watcher(
    config_path: PathBuf,
    core_tx: mpsc::Sender<CoreMsg>,
) -> std::io::Result<ConfigWatcherHandle> {
    use std::ffi::OsStr;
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

    let target_dir = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let Some(target_name) = config_path.file_name().map(OsStr::to_os_string) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "config path must end with a file name",
        ));
    };

    let (wake_rx, wake_tx) =
        pipe_with(PipeFlags::NONBLOCK | PipeFlags::CLOEXEC).map_err(std::io::Error::from)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_t = Arc::clone(&shutdown);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<std::io::Result<()>>(1);

    let thread = thread::Builder::new()
        .name("omniput-core-config".to_string())
        .spawn(move || {
            let inot = match inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC) {
                Ok(fd) => fd,
                Err(err) => {
                    let _ = ready_tx.send(Err(std::io::Error::from(err)));
                    return;
                }
            };

            let arm_watch = |inot_fd: &OwnedFd,
                             current_wd: &mut Option<i32>,
                             current_dir: &mut Option<PathBuf>|
             -> std::io::Result<()> {
                let desired = nearest_existing_dir(&target_dir);
                if current_dir.as_deref() == Some(desired.as_path()) && current_wd.is_some() {
                    return Ok(());
                }
                if let Some(wd) = current_wd.take() {
                    let _ = inotify::remove_watch(inot_fd, wd);
                }
                let flags = if desired == target_dir {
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
                let wd =
                    inotify::add_watch(inot_fd, &desired, flags).map_err(std::io::Error::from)?;
                *current_wd = Some(wd);
                *current_dir = Some(desired);
                Ok(())
            };

            let mut current_wd: Option<i32> = None;
            let mut current_dir: Option<PathBuf> = None;
            if let Err(err) = arm_watch(&inot, &mut current_wd, &mut current_dir) {
                let _ = ready_tx.send(Err(err));
                return;
            }
            let _ = ready_tx.send(Ok(()));

            let mut buf = [MaybeUninit::<u8>::uninit(); 4096];
            let mut wake_drain = [0u8; 64];
            let mut debounce_deadline: Option<Instant> = None;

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
                    Err(_) => break,
                };

                if shutdown_t.load(Ordering::Acquire) {
                    break;
                }

                if ready == 0 {
                    // Debounce window elapsed: parse and push updated config.
                    debounce_deadline = None;
                    if !reload_and_send(&config_path, &core_tx) {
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
                            let watching_target_dir =
                                current_dir.as_deref() == Some(target_dir.as_path());
                            if watching_target_dir {
                                let name_matches = ev
                                    .file_name()
                                    .is_some_and(|n| n.to_bytes() == target_name.as_bytes());
                                if name_matches
                                    || flags.intersects(
                                        ReadFlags::QUEUE_OVERFLOW
                                            | ReadFlags::DELETE_SELF
                                            | ReadFlags::MOVE_SELF,
                                    )
                                {
                                    debounce_deadline = Some(Instant::now() + DEBOUNCE);
                                }
                            } else if target_dir.is_dir() {
                                need_rearm = true;
                                if config_path.exists() {
                                    debounce_deadline = Some(Instant::now() + DEBOUNCE);
                                }
                            }
                        }
                        Err(Errno::AGAIN) => break,
                        Err(_) => break,
                    }
                }
                if need_rearm {
                    let was_target_dir = current_dir.as_deref() == Some(target_dir.as_path());
                    current_wd = None;
                    current_dir = None;
                    if arm_watch(&inot, &mut current_wd, &mut current_dir).is_err() {
                        break;
                    }
                    if !was_target_dir
                        && current_dir.as_deref() == Some(target_dir.as_path())
                        && config_path.exists()
                    {
                        debounce_deadline = Some(Instant::now() + DEBOUNCE);
                    }
                }
            }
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
        thread: Some(thread),
    })
}

#[cfg(target_os = "windows")]
fn spawn_platform_watcher(
    config_path: PathBuf,
    core_tx: mpsc::Sender<CoreMsg>,
) -> std::io::Result<ConfigWatcherHandle> {
    use omniput_backend_windows::{WindowsConfigWatcher, WindowsConfigWatcherWaker};

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_t = Arc::clone(&shutdown);
    let (ready_tx, ready_rx) = mpsc::sync_channel::<std::io::Result<WindowsConfigWatcherWaker>>(1);

    let thread = thread::Builder::new()
        .name("omniput-core-config".to_string())
        .spawn(move || {
            let mut watcher = match WindowsConfigWatcher::new(config_path.clone()) {
                Ok(w) => w,
                Err(err) => {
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
                        if !reload_and_send(&config_path, &core_tx) {
                            break;
                        }
                    }
                    Ok(false) => break,
                    Err(err) => {
                        eprintln!("omniput-core: config watcher stopped: {err}");
                        break;
                    }
                }
            }
        })?;

    let waker = match ready_rx.recv() {
        Ok(Ok(w)) => w,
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
    };

    let wake = Box::new(move || {
        waker.wake();
    });

    Ok(ConfigWatcherHandle {
        shutdown,
        wake,
        thread: Some(thread),
    })
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn spawn_platform_watcher(
    _config_path: PathBuf,
    _core_tx: mpsc::Sender<CoreMsg>,
) -> std::io::Result<ConfigWatcherHandle> {
    Ok(ConfigWatcherHandle {
        shutdown: Arc::new(AtomicBool::new(false)),
        wake: Box::new(|| {}),
        thread: None,
    })
}
