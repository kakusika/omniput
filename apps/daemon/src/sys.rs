//! Isolated platform FFI boundary for `omniput-daemon`.
//!
//! This is the **only** module in `omniput-daemon` where `unsafe_code` is
//! allowed (`unsafe_op_in_unsafe_fn` remains `deny`).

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
    }

    impl Drop for ShutdownWaiter {
        fn drop(&mut self) {
            SIGNAL_WAKE_WRITE_FD.store(-1, Ordering::Release);
        }
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use std::io;
    use std::ptr::null;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicIsize, Ordering};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, INFINITE, SetEvent, WaitForSingleObject,
    };

    static SHUTDOWN_EVENT_HANDLE: AtomicIsize = AtomicIsize::new(0);

    unsafe extern "system" fn console_ctrl_handler(_ctrl_type: u32) -> i32 {
        let raw = SHUTDOWN_EVENT_HANDLE.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: `raw` is a valid manual-reset event handle while the
            // console control handler is registered.
            unsafe {
                SetEvent(raw as HANDLE);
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

    struct EventHandle(usize);

    impl Drop for EventHandle {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: `self.0` is a valid Win32 event handle closed once when the last Arc drops.
                unsafe {
                    CloseHandle(self.0 as HANDLE);
                }
                self.0 = 0;
            }
        }
    }

    /// Thread-safe handle capable of waking [`ShutdownWaiter::wait`] cleanly
    /// when a worker thread encounters a fatal error.
    #[derive(Clone)]
    pub(crate) struct ShutdownWaker {
        event: Arc<EventHandle>,
    }

    impl ShutdownWaker {
        pub(crate) fn wake(&self) {
            // SAFETY: `self.event.0` remains open while `Arc<EventHandle>` is alive.
            unsafe {
                SetEvent(self.event.0 as HANDLE);
            }
        }
    }

    /// Blocks until a console/ctrl shutdown event or [`ShutdownWaker::wake`]
    /// arrives.
    pub(crate) struct ShutdownWaiter {
        event: Arc<EventHandle>,
    }

    impl ShutdownWaiter {
        pub(crate) fn install() -> io::Result<Self> {
            // SAFETY: Null security/name creates an unnamed manual-reset event.
            let raw = unsafe { CreateEventW(null(), 1, 0, null()) };
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            let event = Arc::new(EventHandle(raw as usize));
            SHUTDOWN_EVENT_HANDLE.store(raw as isize, Ordering::Release);
            // SAFETY: `console_ctrl_handler` matches `PHANDLER_ROUTINE` and
            // `Add = 1` registers it.
            if unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), 1) } == 0 {
                let err = io::Error::last_os_error();
                SHUTDOWN_EVENT_HANDLE.store(0, Ordering::Release);
                drop(event);
                return Err(err);
            }
            Ok(Self { event })
        }

        pub(crate) fn waker(&self) -> ShutdownWaker {
            ShutdownWaker {
                event: Arc::clone(&self.event),
            }
        }

        pub(crate) fn wait(&self) {
            // SAFETY: `self.event.0` is a valid Win32 event handle owned by `Self`.
            unsafe {
                WaitForSingleObject(self.event.0 as HANDLE, INFINITE);
            }
        }
    }

    impl Drop for ShutdownWaiter {
        fn drop(&mut self) {
            // SAFETY: Unregisters `console_ctrl_handler` (`Add = 0`).
            unsafe {
                let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), 0);
            }
            SHUTDOWN_EVENT_HANDLE.store(0, Ordering::Release);
        }
    }
}

#[cfg(any(unix, target_os = "windows"))]
pub(crate) use imp::{ShutdownWaiter, ShutdownWaker};

#[cfg(target_os = "windows")]
pub(crate) use imp::ensure_attached_stderr;
