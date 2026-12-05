//! Safe Windows configuration file watcher backed by `ReadDirectoryChangesW`
//! in [`crate::sys`].
//!
//! Watches the config file's containing directory (or nearest existing ancestor
//! directory until the containing directory is created), filters directory
//! change records for the target filename (case-insensitive on Windows), and
//! debounces burst edits before reporting a change.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::WindowsError;
use crate::sys::{DirWaitOutcome, DirWatcherWaker, OverlappedDirWatcher};

const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(50);

/// Thread-safe shutdown waker for [`WindowsConfigWatcher`].
#[derive(Clone)]
pub struct WindowsConfigWatcherWaker {
    inner: DirWatcherWaker,
}

impl WindowsConfigWatcherWaker {
    /// Signals the watcher to stop waiting and exit cleanly.
    pub fn wake(&self) {
        self.inner.wake();
    }
}

/// Synchronous Windows directory watcher for a single configuration file.
pub struct WindowsConfigWatcher {
    target_path: PathBuf,
    target_dir: PathBuf,
    target_name: String,
    waker: DirWatcherWaker,
    watched_dir: Option<PathBuf>,
    watcher: Option<OverlappedDirWatcher>,
    debounce: Duration,
}

impl WindowsConfigWatcher {
    /// Creates a watcher for `target_path` (watching its parent directory, or
    /// the nearest existing ancestor until the parent directory is created).
    pub fn new(target_path: PathBuf) -> Result<Self, WindowsError> {
        let target_dir = target_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let target_name = target_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| WindowsError::Win32 {
                api: "WindowsConfigWatcher::new",
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "config path must end with a file name",
                ),
            })?
            .to_string();

        let waker = DirWatcherWaker::new()?;
        let mut me = Self {
            target_path,
            target_dir,
            target_name,
            waker,
            watched_dir: None,
            watcher: None,
            debounce: DEFAULT_DEBOUNCE,
        };
        me.arm_best_directory()?;
        Ok(me)
    }

    /// Returns a thread-safe waker that unblocks [`Self::wait_for_change`].
    #[must_use]
    pub fn waker(&self) -> WindowsConfigWatcherWaker {
        WindowsConfigWatcherWaker {
            inner: self.waker.clone(),
        }
    }

    /// Blocks until the target config file may have changed (debounced) or the
    /// watcher is woken for shutdown (`Ok(false)`).
    pub fn wait_for_change(&mut self) -> Result<bool, WindowsError> {
        let mut names = Vec::with_capacity(8);
        let mut debounce_deadline: Option<Instant> = None;

        loop {
            if self.waker.is_stopped() {
                return Ok(false);
            }
            self.arm_best_directory()?;

            let timeout = debounce_deadline.map(|dl| dl.saturating_duration_since(Instant::now()));
            let Some(watcher) = self.watcher.as_mut() else {
                return Ok(false);
            };

            match watcher.wait(&self.waker, timeout, &mut names) {
                Ok(DirWaitOutcome::Stopped) => return Ok(false),
                Ok(DirWaitOutcome::Timeout) => {
                    return Ok(true);
                }
                Ok(DirWaitOutcome::Changed { overflow }) => {
                    let watching_target_dir =
                        self.watched_dir.as_deref() == Some(self.target_dir.as_path());
                    if watching_target_dir {
                        let matched = overflow
                            || names
                                .iter()
                                .any(|n| file_name_matches(n, &self.target_name));
                        if matched {
                            debounce_deadline = Some(Instant::now() + self.debounce);
                        }
                    } else if self.target_dir.is_dir() {
                        // Target parent directory appeared; re-arm on it and report if config already exists.
                        self.watched_dir = None;
                        self.watcher = None;
                        self.arm_best_directory()?;
                        if self.target_path.exists() {
                            debounce_deadline = Some(Instant::now() + self.debounce);
                        }
                    }
                }
                Err(_) if !self.target_dir.is_dir() => {
                    // Target parent was removed; fall back to nearest ancestor.
                    self.watched_dir = None;
                    self.watcher = None;
                    self.arm_best_directory()?;
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn arm_best_directory(&mut self) -> Result<(), WindowsError> {
        let desired = nearest_existing_dir(&self.target_dir);
        if self.watched_dir.as_deref() == Some(desired.as_path()) && self.watcher.is_some() {
            return Ok(());
        }
        let w = OverlappedDirWatcher::open(&desired)?;
        self.watched_dir = Some(desired);
        self.watcher = Some(w);
        Ok(())
    }
}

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

fn file_name_matches(changed_rel_path: &str, target_name: &str) -> bool {
    let base = changed_rel_path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(changed_rel_path);
    base.eq_ignore_ascii_case(target_name)
}
