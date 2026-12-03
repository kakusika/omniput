//! Isolated platform FFI boundary for `omniput-daemon`.
//!
//! This is the **only** module in `omniput-daemon` where `unsafe_code` is
//! allowed (`unsafe_op_in_unsafe_fn` remains `deny`).

/// Pure decision for `WM_QUERYENDSESSION` / `WM_ENDSESSION` window messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EndSessionDecision {
    AllowEndSession,
    RunShutdownNow,
    Ignore,
}

#[allow(dead_code)]
pub(crate) const WIN_WM_QUERYENDSESSION: u32 = 0x0011;
#[allow(dead_code)]
pub(crate) const WIN_WM_ENDSESSION: u32 = 0x0016;

/// Classifies a Win32 session-end window message into an [`EndSessionDecision`].
#[allow(dead_code)]
pub(crate) const fn classify_endsession_msg(msg: u32, w_param: usize) -> EndSessionDecision {
    match msg {
        WIN_WM_QUERYENDSESSION => EndSessionDecision::AllowEndSession,
        WIN_WM_ENDSESSION if w_param != 0 => EndSessionDecision::RunShutdownNow,
        WIN_WM_ENDSESSION => EndSessionDecision::Ignore,
        _ => EndSessionDecision::Ignore,
    }
}

#[cfg(unix)]
mod imp {
    use std::ffi::c_void;
    use std::io;
    use std::mem::MaybeUninit;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI32, Ordering};

    static SIGNAL_WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    struct PipeFds {
        read_fd: i32,
        write_fd: i32,
    }

    impl Drop for PipeFds {
        fn drop(&mut self) {
            // SAFETY: Both descriptors are owned by `PipeFds` and closed once when
            // the last `ShutdownWaiter`/`ShutdownWaker` reference drops.
            unsafe {
                libc::close(self.read_fd);
                libc::close(self.write_fd);
            }
        }
    }

    /// Thread-safe handle capable of waking [`ShutdownWaiter::wait`] cleanly
    /// when a worker thread encounters a fatal error.
    #[derive(Clone)]
    pub(crate) struct ShutdownWaker {
        pipe: Arc<PipeFds>,
    }

    impl ShutdownWaker {
        pub(crate) fn wake(&self) {
            let byte: u8 = 1;
            // SAFETY: `self.pipe.write_fd` remains open while `Arc<PipeFds>` is alive.
            unsafe {
                let _ = libc::write(self.pipe.write_fd, (&raw const byte).cast::<c_void>(), 1);
            }
        }
    }

    extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
        let fd = SIGNAL_WAKE_WRITE_FD.load(Ordering::Acquire);
        if fd >= 0 {
            let byte: u8 = 1;
            // SAFETY: `write` is async-signal-safe per POSIX, and `fd` is an
            // open non-blocking pipe descriptor valid while the handler is armed.
            unsafe {
                let _ = libc::write(fd, (&raw const byte).cast::<c_void>(), 1);
            }
        }
    }

    /// Blocks until `SIGTERM`, `SIGINT`, or [`ShutdownWaker::wake`] is delivered,
    /// then disarms the signal handler and releases the pipe on drop.
    pub(crate) struct ShutdownWaiter {
        pipe: Arc<PipeFds>,
    }

    impl ShutdownWaiter {
        pub(crate) fn install() -> io::Result<Self> {
            let mut fds = [0i32; 2];
            // SAFETY: `fds` is a valid 2-element array for `libc::pipe`.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let read_fd = fds[0];
            let write_fd = fds[1];

            for &fd in &[read_fd, write_fd] {
                // SAFETY: `fd` is a valid open pipe descriptor.
                let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
                if flags >= 0 {
                    // SAFETY: Sets `FD_CLOEXEC` on the newly created pipe fd.
                    unsafe {
                        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                    }
                }
            }

            // Make the write end non-blocking so repeated signals never stall
            // inside the async signal handler.
            // SAFETY: `write_fd` is a valid open pipe descriptor.
            let status_flags = unsafe { libc::fcntl(write_fd, libc::F_GETFL) };
            if status_flags >= 0 {
                // SAFETY: Sets `O_NONBLOCK` on `write_fd`.
                unsafe {
                    libc::fcntl(write_fd, libc::F_SETFL, status_flags | libc::O_NONBLOCK);
                }
            }

            let pipe = Arc::new(PipeFds { read_fd, write_fd });
            SIGNAL_WAKE_WRITE_FD.store(write_fd, Ordering::Release);

            // SAFETY: `sigaction` is a C struct zero-initialized before setting
            // `sa_sigaction` and `sa_flags`.
            let mut sa: libc::sigaction = unsafe { MaybeUninit::zeroed().assume_init() };
            sa.sa_sigaction = handle_shutdown_signal as *const () as usize;
            sa.sa_flags = libc::SA_RESTART;
            // SAFETY: `sa.sa_mask` is valid mutable storage for `sigemptyset`.
            unsafe {
                libc::sigemptyset(&raw mut sa.sa_mask);
            }

            for sig in [libc::SIGTERM, libc::SIGINT] {
                // SAFETY: `sa` is initialized with an async-signal-safe handler.
                if unsafe { libc::sigaction(sig, &raw const sa, std::ptr::null_mut()) } != 0 {
                    let err = io::Error::last_os_error();
                    SIGNAL_WAKE_WRITE_FD.store(-1, Ordering::Release);
                    drop(pipe);
                    return Err(err);
                }
            }

            Ok(Self { pipe })
        }

        pub(crate) fn waker(&self) -> ShutdownWaker {
            ShutdownWaker {
                pipe: Arc::clone(&self.pipe),
            }
        }

        pub(crate) fn wait(&self) {
            let mut buf = [0u8; 16];
            loop {
                // SAFETY: `self.pipe.read_fd` is open and `buf` is valid writable storage.
                let n = unsafe {
                    libc::read(
                        self.pipe.read_fd,
                        buf.as_mut_ptr().cast::<c_void>(),
                        buf.len(),
                    )
                };
                if n >= 0 {
                    break;
                }
                if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break;
                }
            }
        }

        pub(crate) fn wait_with_shutdown(&self, on_shutdown: impl FnOnce()) {
            self.wait();
            on_shutdown();
        }
    }

    impl Drop for ShutdownWaiter {
        fn drop(&mut self) {
            SIGNAL_WAKE_WRITE_FD.store(-1, Ordering::Release);
        }
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use std::cell::RefCell;
    use std::io;
    use std::mem::size_of;
    use std::ptr::{null, null_mut};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use windows_sys::Win32::Foundation::{
        HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, POINT, WPARAM,
    };
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
        PostMessageW, PostQuitMessage, RegisterClassExW, TranslateMessage, UnregisterClassW,
        WM_APP, WM_CLOSE, WM_DESTROY, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    use super::{EndSessionDecision, classify_endsession_msg};

    const WM_APP_SHUTDOWN: u32 = WM_APP + 1;

    struct WakeTarget {
        woken: AtomicBool,
        hwnd: AtomicUsize,
    }

    impl WakeTarget {
        fn wake(&self) {
            self.woken.store(true, Ordering::Release);
            let raw_hwnd = self.hwnd.load(Ordering::Acquire);
            if raw_hwnd != 0 {
                // SAFETY: `raw_hwnd` is a live hidden window created on the waiter thread;
                // `PostMessageW` is thread-safe.
                unsafe {
                    let _ = PostMessageW(raw_hwnd as HWND, WM_APP_SHUTDOWN, 0, 0);
                }
            }
        }
    }

    static CTRL_WAKE_TARGET: AtomicUsize = AtomicUsize::new(0);

    thread_local! {
        static END_SESSION_CB: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    unsafe extern "system" fn console_ctrl_handler(_ctrl_type: u32) -> i32 {
        let ptr = CTRL_WAKE_TARGET.load(Ordering::Acquire) as *const WakeTarget;
        if !ptr.is_null() {
            // SAFETY: `CTRL_WAKE_TARGET` holds `Arc::as_ptr` of `ShutdownWaiter.wake_target`,
            // cleared in `ShutdownWaiter::drop` after unregistering `console_ctrl_handler`.
            unsafe {
                (&*ptr).wake();
            }
            1
        } else {
            0
        }
    }

    fn stderr_handle_valid() -> bool {
        // SAFETY: `GetStdHandle(STD_ERROR_HANDLE)` is safe to call anytime.
        let h = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
        !h.is_null() && h != INVALID_HANDLE_VALUE
    }

    /// Returns `true` if `stderr` is attached (including via an inherited
    /// pipe/redirect or attaching to a parent console when invoked by a
    /// developer from a terminal). Returns `false` when running detached (e.g.
    /// under Task Scheduler).
    pub(crate) fn ensure_attached_stderr() -> bool {
        if stderr_handle_valid() {
            return true;
        }
        // SAFETY: `ATTACH_PARENT_PROCESS` safely attempts to attach to the
        // launching console if one exists and fails silently otherwise.
        let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
        stderr_handle_valid()
    }

    /// Thread-safe handle capable of waking [`ShutdownWaiter`] cleanly
    /// when a worker thread encounters a fatal error.
    #[derive(Clone)]
    pub(crate) struct ShutdownWaker {
        target: Arc<WakeTarget>,
    }

    impl ShutdownWaker {
        pub(crate) fn wake(&self) {
            self.target.wake();
        }
    }

    unsafe extern "system" fn session_wnd_proc(
        hwnd: HWND,
        msg: u32,
        w_param: WPARAM,
        l_param: LPARAM,
    ) -> LRESULT {
        match classify_endsession_msg(msg, w_param) {
            EndSessionDecision::AllowEndSession => return 1,
            EndSessionDecision::RunShutdownNow => {
                let cb = END_SESSION_CB.with_borrow_mut(Option::take);
                if let Some(f) = cb {
                    f();
                }
                // SAFETY: Ends the waiter message loop once shutdown finishes.
                unsafe {
                    PostQuitMessage(0);
                }
                return 0;
            }
            EndSessionDecision::Ignore if msg == super::WIN_WM_ENDSESSION => return 0,
            EndSessionDecision::Ignore => {}
        }
        match msg {
            WM_APP_SHUTDOWN | WM_CLOSE => {
                // SAFETY: `hwnd` is owned by the current thread.
                unsafe {
                    DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                // SAFETY: Ends the waiter's `GetMessageW` loop cleanly.
                unsafe {
                    PostQuitMessage(0);
                }
                0
            }
            // SAFETY: Standard fallback window procedure for unhandled messages.
            _ => unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) },
        }
    }

    /// Blocks until a console/ctrl shutdown event, `WM_ENDSESSION`, or
    /// [`ShutdownWaker::wake`] arrives.
    pub(crate) struct ShutdownWaiter {
        target: Arc<WakeTarget>,
    }

    impl ShutdownWaiter {
        pub(crate) fn install() -> io::Result<Self> {
            let target = Arc::new(WakeTarget {
                woken: AtomicBool::new(false),
                hwnd: AtomicUsize::new(0),
            });
            CTRL_WAKE_TARGET.store(Arc::as_ptr(&target) as usize, Ordering::Release);
            // SAFETY: `console_ctrl_handler` matches `PHANDLER_ROUTINE` and
            // `Add = 1` registers it.
            if unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), 1) } == 0 {
                let err = io::Error::last_os_error();
                CTRL_WAKE_TARGET.store(0, Ordering::Release);
                return Err(err);
            }
            Ok(Self { target })
        }

        pub(crate) fn waker(&self) -> ShutdownWaker {
            ShutdownWaker {
                target: Arc::clone(&self.target),
            }
        }

        pub(crate) fn wait_with_shutdown(&self, on_shutdown: impl FnOnce() + 'static) {
            if self.target.woken.load(Ordering::Acquire) {
                on_shutdown();
                return;
            }

            // SAFETY: Passing null returns the current module's HINSTANCE.
            let hinstance = unsafe { GetModuleHandleW(null()) };
            // SAFETY: Always safe to query current thread ID.
            let tid = unsafe { GetCurrentThreadId() };
            let class_name: Vec<u16> = format!("omniput_daemon_session_{tid}\0")
                .encode_utf16()
                .collect();

            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(session_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: null_mut(),
            };

            // SAFETY: `wc` is fully initialized and `class_name` is NUL-terminated.
            let atom = unsafe { RegisterClassExW(&wc) };
            if atom == 0 {
                on_shutdown();
                return;
            }

            let empty_title: [u16; 1] = [0];
            // SAFETY: Hidden top-level `WS_POPUP` window receives `WM_QUERYENDSESSION`/`WM_ENDSESSION`.
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    class_name.as_ptr(),
                    empty_title.as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    null_mut(),
                    null_mut(),
                    hinstance,
                    null(),
                )
            };
            if hwnd.is_null() {
                // SAFETY: `class_name` was registered on this module.
                unsafe {
                    UnregisterClassW(class_name.as_ptr(), hinstance);
                }
                on_shutdown();
                return;
            }

            END_SESSION_CB.with_borrow_mut(|slot| {
                *slot = Some(Box::new(on_shutdown));
            });
            self.target.hwnd.store(hwnd as usize, Ordering::Release);

            if !self.target.woken.load(Ordering::Acquire) {
                let mut msg = MSG {
                    hwnd: null_mut(),
                    message: 0,
                    wParam: 0,
                    lParam: 0,
                    time: 0,
                    pt: POINT { x: 0, y: 0 },
                };
                loop {
                    // SAFETY: `msg` is valid stack storage.
                    let ret = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
                    if ret <= 0 {
                        break;
                    }
                    // SAFETY: `msg` was populated by `GetMessageW`.
                    unsafe {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }

            self.target.hwnd.store(0, Ordering::Release);
            let remaining = END_SESSION_CB.with_borrow_mut(Option::take);
            // SAFETY: `hwnd` is owned by the current thread; destroy if still alive and unregister class.
            unsafe {
                let _ = DestroyWindow(hwnd);
                UnregisterClassW(class_name.as_ptr(), hinstance);
            }
            if let Some(f) = remaining {
                f();
            }
        }
    }

    impl Drop for ShutdownWaiter {
        fn drop(&mut self) {
            // SAFETY: Unregisters `console_ctrl_handler` (`Add = 0`).
            unsafe {
                let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 0);
            }
            CTRL_WAKE_TARGET.store(0, Ordering::Release);
            let _ = HANDLE::default();
        }
    }
}

#[cfg(any(unix, target_os = "windows"))]
pub(crate) use imp::{ShutdownWaiter, ShutdownWaker};

#[cfg(target_os = "windows")]
pub(crate) use imp::ensure_attached_stderr;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endsession_classifier_allows_query_and_triggers_only_when_ending() {
        assert_eq!(
            classify_endsession_msg(WIN_WM_QUERYENDSESSION, 0),
            EndSessionDecision::AllowEndSession
        );
        assert_eq!(
            classify_endsession_msg(WIN_WM_ENDSESSION, 1),
            EndSessionDecision::RunShutdownNow
        );
        assert_eq!(
            classify_endsession_msg(WIN_WM_ENDSESSION, 0),
            EndSessionDecision::Ignore
        );
    }
}
