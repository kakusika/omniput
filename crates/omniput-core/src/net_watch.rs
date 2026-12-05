//! Off-hot-path network interface and address change watcher.
//!
//! - **Linux:** Listens to kernel `NETLINK_ROUTE` multicast notifications
//!   (`RTMGRP_LINK | RTMGRP_IPV4_IFADDR | RTMGRP_IPV6_IFADDR`) via `rustix`
//!   with zero `unsafe` code, multiplexed with a non-blocking shutdown pipe via
//!   `poll(2)` and debounced (`150 ms`) so multi-step interface reconfiguration
//!   produces a single refresh signal.
//! - **Windows:** Delegates to `omniput_backend_windows::WindowsNetWatcher`
//!   (`NotifyIpInterfaceChange` + `NotifyUnicastIpAddressChange`).
//! - **Tests:** [`FakeNetworkWatcher`] plugs into [`NetworkWatcherSource::Custom`]
//!   so tests exercise the real watcher thread and `CoreLoop` refresh/reconnect
//!   handling without touching live OS network interfaces.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use crate::daemon::{CoreMsg, DaemonLogger};

/// Debounce window on Linux before emitting `CoreMsg::NetworkInterfacesChanged`.
#[cfg(target_os = "linux")]
const NET_CHANGE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(150);

/// Blocking interface-change waiter implemented by custom/test watchers.
pub trait NetChangeWaiter: Send {
    /// Blocks until an interface/address change occurs (`Ok(true)`) or stop was
    /// requested (`Ok(false)`).
    fn wait_for_change(&mut self) -> Result<bool, String>;
}

/// Thread-safe callback that unblocks a [`NetChangeWaiter`] on daemon shutdown.
pub type NetWatchStopFn = Arc<dyn Fn() + Send + Sync>;

/// Factory producing a `(waiter, stop_fn)` pair for [`NetworkWatcherSource::Custom`].
pub type NetworkWatcherFactory =
    Arc<dyn Fn() -> Result<(Box<dyn NetChangeWaiter>, NetWatchStopFn), String> + Send + Sync>;

/// Configures how [`CoreDaemon`](crate::CoreDaemon) observes local network
/// interface and IP address changes.
#[derive(Clone, Default)]
pub enum NetworkWatcherSource {
    /// Do not spawn an OS network watcher (default in unit/integration tests).
    #[default]
    Disabled,
    /// Use the native OS watcher (Linux netlink / Windows IP Helper).
    Platform,
    /// Use a caller-supplied watcher factory (for fake/test watchers).
    Custom(NetworkWatcherFactory),
}

impl std::fmt::Debug for NetworkWatcherSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => f.write_str("Disabled"),
            Self::Platform => f.write_str("Platform"),
            Self::Custom(_) => f.write_str("Custom(..)"),
        }
    }
}

/// Deterministic in-memory interface-change watcher for daemon pipeline tests.
#[derive(Clone, Debug)]
pub struct FakeNetworkWatcher {
    inner: Arc<FakeNetWatchInner>,
}

#[derive(Debug)]
struct FakeNetWatchInner {
    state: Mutex<FakeNetWatchState>,
    cv: Condvar,
}

#[derive(Debug)]
struct FakeNetWatchState {
    pending_triggers: u64,
    stopped: bool,
}

impl FakeNetworkWatcher {
    /// Creates a new fake network watcher handle that starts idle.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(FakeNetWatchInner {
                state: Mutex::new(FakeNetWatchState {
                    pending_triggers: 0,
                    stopped: false,
                }),
                cv: Condvar::new(),
            }),
        }
    }

    /// Simulates a local network interface or IP address change event.
    pub fn trigger(&self) {
        let mut st = self.inner.state.lock().unwrap();
        st.pending_triggers = st.pending_triggers.saturating_add(1);
        self.inner.cv.notify_all();
    }

    /// Returns a [`NetworkWatcherSource::Custom`] value wired to this handle.
    #[must_use]
    pub fn source(&self) -> NetworkWatcherSource {
        let inner = Arc::clone(&self.inner);
        NetworkWatcherSource::Custom(Arc::new(move || {
            let waiter = Box::new(FakeNetWaiter {
                inner: Arc::clone(&inner),
            });
            let stop_inner = Arc::clone(&inner);
            let stop_fn: NetWatchStopFn = Arc::new(move || {
                let mut st = stop_inner.state.lock().unwrap();
                st.stopped = true;
                stop_inner.cv.notify_all();
            });
            Ok((waiter, stop_fn))
        }))
    }
}

impl Default for FakeNetworkWatcher {
    fn default() -> Self {
        Self::new()
    }
}

struct FakeNetWaiter {
    inner: Arc<FakeNetWatchInner>,
}

impl NetChangeWaiter for FakeNetWaiter {
    fn wait_for_change(&mut self) -> Result<bool, String> {
        let mut st = self.inner.state.lock().unwrap();
        while !st.stopped && st.pending_triggers == 0 {
            st = self.inner.cv.wait(st).unwrap();
        }
        if st.stopped {
            return Ok(false);
        }
        st.pending_triggers = 0;
        Ok(true)
    }
}

pub(crate) struct NetWatchHandle {
    stop_flag: Arc<AtomicBool>,
    stop_fn: Option<NetWatchStopFn>,
    thread: Option<JoinHandle<()>>,
}

impl NetWatchHandle {
    pub(crate) fn spawn(
        source: &NetworkWatcherSource,
        core_tx: mpsc::Sender<CoreMsg>,
        logger: DaemonLogger,
    ) -> Option<Self> {
        match source {
            NetworkWatcherSource::Disabled => None,
            NetworkWatcherSource::Custom(factory) => {
                let (mut waiter, stop_fn) = match factory() {
                    Ok(pair) => pair,
                    Err(err) => {
                        logger.log(&format!("omniput-core: custom net watcher disabled: {err}"));
                        return None;
                    }
                };
                let stop_flag = Arc::new(AtomicBool::new(false));
                let stop_c = Arc::clone(&stop_flag);
                let stop_fn_c = Arc::clone(&stop_fn);
                let logger_c = logger.clone();
                let thread = match thread::Builder::new()
                    .name("omniput-net-watch".to_string())
                    .spawn(move || {
                        while !stop_c.load(Ordering::Acquire) {
                            match waiter.wait_for_change() {
                                Ok(true) => {
                                    if core_tx.send(CoreMsg::NetworkInterfacesChanged).is_err() {
                                        break;
                                    }
                                }
                                Ok(false) => break,
                                Err(err) => {
                                    logger_c
                                        .log(&format!("omniput-core: net watcher stopped: {err}"));
                                    break;
                                }
                            }
                        }
                    }) {
                    Ok(h) => h,
                    Err(err) => {
                        stop_fn();
                        logger.log(&format!(
                            "omniput-core: failed to spawn net watcher thread: {err}"
                        ));
                        return None;
                    }
                };
                Some(Self {
                    stop_flag,
                    stop_fn: Some(stop_fn_c),
                    thread: Some(thread),
                })
            }
            NetworkWatcherSource::Platform => spawn_platform(core_tx, logger),
        }
    }

    pub(crate) fn shutdown(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(stop) = self.stop_fn.take() {
            stop();
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for NetWatchHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(target_os = "linux")]
fn spawn_platform(core_tx: mpsc::Sender<CoreMsg>, logger: DaemonLogger) -> Option<NetWatchHandle> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::fd::OwnedFd;
    use rustix::io::Errno;
    use rustix::net::netlink::SocketAddrNetlink;
    use rustix::net::{AddressFamily, SocketFlags, SocketType, bind, socket_with};
    use rustix::pipe::{PipeFlags, pipe_with};
    use std::time::Instant;

    const RTMGRP_LINK: u32 = 1 << 0;
    const RTMGRP_IPV4_IFADDR: u32 = 1 << 4;
    const RTMGRP_IPV6_IFADDR: u32 = 1 << 8;

    let nl_sock: OwnedFd = match socket_with(
        AddressFamily::NETLINK,
        SocketType::RAW,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    ) {
        Ok(fd) => fd,
        Err(err) => {
            logger.log(&format!(
                "omniput-core: netlink socket unavailable, interface-change watch disabled: {err}"
            ));
            return None;
        }
    };

    let nl_addr = SocketAddrNetlink::new(0, RTMGRP_LINK | RTMGRP_IPV4_IFADDR | RTMGRP_IPV6_IFADDR);
    if let Err(err) = bind(&nl_sock, &nl_addr) {
        logger.log(&format!(
            "omniput-core: netlink bind failed, interface-change watch disabled: {err}"
        ));
        return None;
    }

    let (wake_rx, wake_tx) = match pipe_with(PipeFlags::NONBLOCK | PipeFlags::CLOEXEC) {
        Ok(pair) => pair,
        Err(err) => {
            logger.log(&format!(
                "omniput-core: net-watch wake pipe failed, interface-change watch disabled: {err}"
            ));
            return None;
        }
    };

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop_flag);
    let wake_tx = Arc::new(wake_tx);
    let wake_tx_stop = Arc::clone(&wake_tx);
    let stop_fn: NetWatchStopFn = Arc::new(move || {
        let _ = rustix::io::write(&*wake_tx_stop, &[1u8]);
    });
    let logger_c = logger.clone();

    let thread = match thread::Builder::new()
        .name("omniput-net-watch".to_string())
        .spawn(move || {
            let mut buf = [0u8; 8192];
            let mut debounce_deadline: Option<Instant> = None;
            while !stop_c.load(Ordering::Acquire) {
                let ts_storage;
                let timeout = if let Some(deadline) = debounce_deadline {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    ts_storage = Timespec {
                        tv_sec: rem.as_secs() as _,
                        tv_nsec: rem.subsec_nanos() as _,
                    };
                    Some(&ts_storage)
                } else {
                    None
                };

                let mut fds = [
                    PollFd::new(&nl_sock, PollFlags::IN),
                    PollFd::new(&wake_rx, PollFlags::IN),
                ];
                match poll(&mut fds, timeout) {
                    Ok(_) => {}
                    Err(Errno::INTR) => continue,
                    Err(err) => {
                        logger_c.log(&format!("omniput-core: net-watch poll failed: {err}"));
                        break;
                    }
                }

                if stop_c.load(Ordering::Acquire) || fds[1].revents().contains(PollFlags::IN) {
                    break;
                }

                if fds[0].revents().contains(PollFlags::IN) {
                    let mut saw_event = false;
                    loop {
                        match rustix::io::read(&nl_sock, &mut buf) {
                            Ok(0) => break,
                            Ok(_) => saw_event = true,
                            Err(Errno::AGAIN) | Err(Errno::INTR) => break,
                            Err(Errno::NOBUFS) => {
                                // Kernel dropped burst messages on buffer pressure; interfaces changed.
                                saw_event = true;
                            }
                            Err(err) => {
                                logger_c.log(&format!("omniput-core: netlink read failed: {err}"));
                                return;
                            }
                        }
                    }
                    if saw_event {
                        debounce_deadline = Some(Instant::now() + NET_CHANGE_DEBOUNCE);
                    }
                }

                if let Some(deadline) = debounce_deadline
                    && Instant::now() >= deadline
                {
                    debounce_deadline = None;
                    if core_tx.send(CoreMsg::NetworkInterfacesChanged).is_err() {
                        break;
                    }
                }
            }
            drop(wake_tx);
        }) {
        Ok(h) => h,
        Err(err) => {
            logger.log(&format!(
                "omniput-core: failed to spawn net-watch thread: {err}"
            ));
            return None;
        }
    };

    Some(NetWatchHandle {
        stop_flag,
        stop_fn: Some(stop_fn),
        thread: Some(thread),
    })
}

#[cfg(target_os = "windows")]
fn spawn_platform(core_tx: mpsc::Sender<CoreMsg>, logger: DaemonLogger) -> Option<NetWatchHandle> {
    use omniput_backend_windows::{WindowsNetWatcher, WindowsNetWatcherWaker};

    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<WindowsNetWatcherWaker, String>>(1);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop_flag);
    let logger_c = logger.clone();

    let thread = match thread::Builder::new()
        .name("omniput-net-watch".to_string())
        .spawn(move || {
            let watcher = match WindowsNetWatcher::new() {
                Ok(w) => w,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.to_string()));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(watcher.waker()));
            while !stop_c.load(Ordering::Acquire) {
                match watcher.wait_for_change() {
                    Ok(true) => {
                        if core_tx.send(CoreMsg::NetworkInterfacesChanged).is_err() {
                            break;
                        }
                    }
                    Ok(false) => break,
                    Err(err) => {
                        logger_c.log(&format!("omniput-core: Windows net watcher failed: {err}"));
                        break;
                    }
                }
            }
        }) {
        Ok(h) => h,
        Err(err) => {
            logger.log(&format!(
                "omniput-core: failed to spawn Windows net-watch thread: {err}"
            ));
            return None;
        }
    };

    match ready_rx.recv() {
        Ok(Ok(waker)) => {
            let stop_fn: NetWatchStopFn = Arc::new(move || {
                waker.wake();
            });
            Some(NetWatchHandle {
                stop_flag,
                stop_fn: Some(stop_fn),
                thread: Some(thread),
            })
        }
        Ok(Err(err)) => {
            let _ = thread.join();
            logger.log(&format!(
                "omniput-core: Windows net watcher unavailable: {err}"
            ));
            None
        }
        Err(_) => {
            let _ = thread.join();
            logger.log("omniput-core: Windows net watcher init aborted");
            None
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn spawn_platform(
    _core_tx: mpsc::Sender<CoreMsg>,
    _logger: DaemonLogger,
) -> Option<NetWatchHandle> {
    None
}
