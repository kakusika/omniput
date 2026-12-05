//! Isolated Win32 FFI boundary for `omniput-ipc`.
//!
//! This is the **only** module in `omniput-ipc` where `unsafe_code` is allowed
//! (`unsafe_op_in_unsafe_fn` remains `deny`). Every Win32 API call is wrapped
//! in a small safe function or RAII guard, and every `unsafe` block and
//! `unsafe impl` carries its own `// SAFETY:` justification.

use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE, SET_ACCESS, SetEntriesInAclW, TRUSTEE_IS_SID,
    TRUSTEE_IS_USER, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    ACL, GetTokenInformation, InitializeSecurityDescriptor, NO_INHERITANCE, SECURITY_ATTRIBUTES,
    SECURITY_DESCRIPTOR, SetSecurityDescriptorDacl, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE,
    FILE_FLAG_OVERLAPPED, FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, INFINITE, OpenProcessToken, SetEvent, WaitForMultipleObjects,
    WaitForSingleObject,
};

const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
const CANCEL_WAIT_MS: u32 = 50;

/// Outcome of waiting on two Win32 synchronization events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitEitherOutcome {
    First,
    SecondOrError,
}

/// Error returned by [`create_named_pipe`].
pub(crate) enum CreatePipeError {
    AlreadyRunning,
    Io(io::Error),
}

/// Owned Win32 kernel handle closed once on drop.
struct OwnedHandle(HANDLE);

// SAFETY: Win32 kernel handles (events, tokens) are process-wide OS objects
// that can be transferred safely across threads.
unsafe impl Send for OwnedHandle {}

// SAFETY: Sharing a read-only handle value for thread-safe Win32 wait/signal
// calls (`SetEvent`, `WaitFor*`) requires no external synchronization.
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` is an owned Win32 kernel handle that has not yet
            // been closed and is invalidated immediately afterward.
            unsafe {
                CloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
}

/// Owned Win32 ACL allocated by `SetEntriesInAclW` and freed via `LocalFree`.
struct OwnedAcl(*mut ACL);

impl Drop for OwnedAcl {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated by `SetEntriesInAclW` and is freed
            // once on drop via `LocalFree`.
            unsafe {
                LocalFree(self.0.cast::<c_void>());
            }
            self.0 = null_mut();
        }
    }
}

/// Safe wrapper for a Win32 manual-reset synchronization event.
pub(crate) struct WinEvent(OwnedHandle);

impl WinEvent {
    /// Creates an unnamed, manual-reset, initially non-signaled Win32 event.
    pub(crate) fn new_manual_reset() -> io::Result<Self> {
        // SAFETY: Null security attributes and name create a private unnamed
        // manual-reset event (`bManualReset = 1`, `bInitialState = 0`).
        let h = unsafe { CreateEventW(null(), 1, 0, null()) };
        if h.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(OwnedHandle(h)))
        }
    }

    /// Signals the event, waking any thread waiting on it.
    pub(crate) fn signal(&self) {
        // SAFETY: `self.0.0` is a valid event handle owned by `Self` until drop.
        unsafe {
            SetEvent(self.0.0);
        }
    }

    /// Waits up to `timeout_ms` milliseconds for this event to be signaled.
    pub(crate) fn wait_timeout(&self, timeout_ms: u32) {
        // SAFETY: `self.0.0` is a valid event handle owned by `Self` until drop.
        unsafe {
            WaitForSingleObject(self.0.0, timeout_ms);
        }
    }

    /// Waits indefinitely until either `first` or `second` is signaled.
    pub(crate) fn wait_either(first: &Self, second: &Self) -> WaitEitherOutcome {
        let handles = [first.0.0, second.0.0];
        // SAFETY: `handles` holds two valid event handles alive for the duration
        // of the wait (`nCount = 2`, `bWaitAll = 0`).
        let res = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        if res == WAIT_OBJECT_0 {
            WaitEitherOutcome::First
        } else {
            WaitEitherOutcome::SecondOrError
        }
    }
}

/// Owned Win32 named-pipe handle flushed and closed once on drop.
pub(crate) struct PipeHandle {
    handle: HANDLE,
    is_server: bool,
}

// SAFETY: Win32 named-pipe kernel handles are process-wide objects not bound
// to the thread that created them.
unsafe impl Send for PipeHandle {}

// SAFETY: Concurrent overlapped `ReadFile`/`WriteFile` calls with distinct
// `OVERLAPPED` structures on one overlapped pipe handle are thread-safe.
unsafe impl Sync for PipeHandle {}

impl Drop for PipeHandle {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            // SAFETY: `self.handle` is a valid open pipe handle owned by `Self`
            // until drop.
            unsafe {
                let _ = FlushFileBuffers(self.handle);
            }
            if self.is_server {
                // SAFETY: `self.handle` is a server-side named-pipe handle
                // being torn down prior to closing.
                unsafe {
                    let _ = DisconnectNamedPipe(self.handle);
                }
            }
            // SAFETY: `self.handle` is closed once on drop and cleared immediately.
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = null_mut();
        }
    }
}

struct CurrentUserDacl {
    _token_buf: Vec<u8>,
    _acl: OwnedAcl,
    sd: SECURITY_DESCRIPTOR,
}

impl CurrentUserDacl {
    fn for_current_user() -> io::Result<Self> {
        let token = open_current_process_token()?;
        let token_buf = query_token_user(&token)?;
        let user_sid = read_token_user_sid(&token_buf)?;
        let acl = build_current_user_acl(user_sid)?;
        let sd = init_security_descriptor_with_dacl(&acl)?;
        Ok(Self {
            _token_buf: token_buf,
            _acl: acl,
            sd,
        })
    }

    fn security_attributes(&mut self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: (&raw mut self.sd).cast::<c_void>(),
            bInheritHandle: 0,
        }
    }
}

fn open_current_process_token() -> io::Result<OwnedHandle> {
    let mut token: HANDLE = null_mut();
    // SAFETY: `GetCurrentProcess()` returns a valid pseudo-handle and `token` is
    // a valid out-pointer for `OpenProcessToken`.
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(OwnedHandle(token))
    }
}

fn query_token_user(token: &OwnedHandle) -> io::Result<Vec<u8>> {
    let mut needed: u32 = 0;
    // SAFETY: Passing a null buffer with length `0` queries the required byte
    // count for `TokenUser` into `needed`.
    unsafe {
        GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut needed);
    }

    let mut token_buf = vec![0u8; (needed as usize).max(size_of::<TOKEN_USER>())];
    // SAFETY: `token.0` is a valid `TOKEN_QUERY` handle and `token_buf` has
    // `token_buf.len()` writable bytes for `GetTokenInformation`.
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            token_buf.as_mut_ptr().cast::<c_void>(),
            token_buf.len() as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(token_buf)
    }
}

fn read_token_user_sid(token_buf: &[u8]) -> io::Result<*mut c_void> {
    if token_buf.len() < size_of::<TOKEN_USER>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "TokenUser buffer smaller than TOKEN_USER",
        ));
    }
    // SAFETY: `token_buf` contains at least `size_of::<TOKEN_USER>()` bytes
    // populated by `GetTokenInformation(..., TokenUser, ...)`; `read_unaligned`
    // avoids any alignment assumption on the byte slice.
    let token_user = unsafe { token_buf.as_ptr().cast::<TOKEN_USER>().read_unaligned() };
    Ok(token_user.User.Sid)
}

fn build_current_user_acl(user_sid: *mut c_void) -> io::Result<OwnedAcl> {
    let ea = EXPLICIT_ACCESS_W {
        grfAccessPermissions: FILE_ALL_ACCESS,
        grfAccessMode: SET_ACCESS,
        grfInheritance: NO_INHERITANCE,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: user_sid.cast::<u16>(),
        },
    };

    let mut acl_ptr: *mut ACL = null_mut();
    // SAFETY: `ea` references `user_sid` owned by the caller's token buffer;
    // `SetEntriesInAclW` writes a newly allocated `ACL` into `acl_ptr`.
    let err_code = unsafe { SetEntriesInAclW(1, &ea, null(), &mut acl_ptr) };
    if err_code != 0 {
        Err(io::Error::from_raw_os_error(err_code as i32))
    } else {
        Ok(OwnedAcl(acl_ptr))
    }
}

fn init_security_descriptor_with_dacl(acl: &OwnedAcl) -> io::Result<SECURITY_DESCRIPTOR> {
    // SAFETY: `SECURITY_DESCRIPTOR` is a C struct for which all-zero bits are a
    // valid pre-init representation passed to `InitializeSecurityDescriptor`.
    let mut sd: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
    // SAFETY: `sd` is stack-allocated and mutable; `InitializeSecurityDescriptor`
    // initializes it at `SECURITY_DESCRIPTOR_REVISION`.
    let init_ok = unsafe {
        InitializeSecurityDescriptor((&raw mut sd).cast::<c_void>(), SECURITY_DESCRIPTOR_REVISION)
    };
    if init_ok == 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `sd` is initialized and `acl.0` is a valid `ACL` kept alive by
    // the caller alongside `sd` (`bDaclPresent = 1`, `bDaclDefaulted = 0`).
    let dacl_ok = unsafe { SetSecurityDescriptorDacl((&raw mut sd).cast::<c_void>(), 1, acl.0, 0) };
    if dacl_ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sd)
}

/// Creates a server-side overlapped named-pipe instance protected by a
/// current-user-only DACL and `PIPE_REJECT_REMOTE_CLIENTS`.
pub(crate) fn create_named_pipe(
    name_wide: &[u16],
    first: bool,
    buffer_bytes: u32,
) -> Result<PipeHandle, CreatePipeError> {
    debug_assert_eq!(name_wide.last(), Some(&0));
    let mut dacl = CurrentUserDacl::for_current_user().map_err(CreatePipeError::Io)?;
    let mut sa = dacl.security_attributes();
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;

    // SAFETY: `name_wide` is NUL-terminated and `sa` points to `dacl.sd` and
    // `dacl._acl` which remain alive across `CreateNamedPipeW`.
    let h = unsafe {
        CreateNamedPipeW(
            name_wide.as_ptr(),
            open_mode,
            pipe_mode,
            255,
            buffer_bytes,
            buffer_bytes,
            0,
            &raw mut sa,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        let err = io::Error::last_os_error();
        if first && err.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) {
            return Err(CreatePipeError::AlreadyRunning);
        }
        return Err(CreatePipeError::Io(err));
    }
    Ok(PipeHandle {
        handle: h,
        is_server: true,
    })
}

/// Opens a client connection to an existing named pipe in overlapped mode.
pub(crate) fn open_named_pipe(name_wide: &[u16]) -> io::Result<PipeHandle> {
    debug_assert_eq!(name_wide.last(), Some(&0));
    // SAFETY: `name_wide` is NUL-terminated; opens the existing named pipe with
    // `FILE_FLAG_OVERLAPPED` and default security attributes.
    let h = unsafe {
        CreateFileW(
            name_wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(PipeHandle {
            handle: h,
            is_server: false,
        })
    }
}

/// Waits for a client to connect to `pipe`, aborting cleanly if `stop_event`
/// fires. Returns `Ok(true)` if connected, `Ok(false)` if stopped.
pub(crate) fn connect_named_pipe_overlapped(
    pipe: &PipeHandle,
    connect_event: &WinEvent,
    stop_event: &WinEvent,
) -> io::Result<bool> {
    // SAFETY: `OVERLAPPED` is a POD C struct for which all-zero bits are a
    // valid initial state before assigning `hEvent`.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = connect_event.0.0;

    // SAFETY: `pipe.handle` is an overlapped server pipe and `ov` remains
    // pinned on this stack frame until completion or cancellation below.
    let ok = unsafe { ConnectNamedPipe(pipe.handle, &raw mut ov) };
    if ok == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
            if WinEvent::wait_either(connect_event, stop_event) != WaitEitherOutcome::First {
                // SAFETY: Cancels the pending `ConnectNamedPipe` using `ov`
                // while `ov` is still valid on this stack frame.
                unsafe {
                    CancelIoEx(pipe.handle, &raw mut ov);
                }
                connect_event.wait_timeout(CANCEL_WAIT_MS);
                return Ok(false);
            }
        } else if err.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) {
            return Err(err);
        }
    }
    Ok(true)
}

/// Reads bytes from an overlapped named pipe, returning `Ok(0)` on clean pipe
/// closure or when `stop_event` is signaled.
pub(crate) fn read_pipe_overlapped(
    pipe: &PipeHandle,
    event: &WinEvent,
    stop_event: Option<&WinEvent>,
    buf: &mut [u8],
) -> io::Result<usize> {
    // SAFETY: `OVERLAPPED` is a POD C struct for which all-zero bits are a
    // valid initial state before assigning `hEvent`.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = event.0.0;
    let mut read_bytes: u32 = 0;

    // SAFETY: `pipe.handle` is a valid overlapped pipe handle; `buf` and `ov`
    // remain valid and unmoved until `GetOverlappedResult` or `CancelIoEx`.
    let ok = unsafe {
        ReadFile(
            pipe.handle,
            buf.as_mut_ptr(),
            buf.len().min(u32::MAX as usize) as u32,
            &mut read_bytes,
            &raw mut ov,
        )
    };
    if ok != 0 {
        return Ok(read_bytes as usize);
    }

    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
        if is_pipe_closed_err(&err) {
            return Ok(0);
        }
        return Err(err);
    }

    if let Some(stop_ev) = stop_event
        && WinEvent::wait_either(event, stop_ev) != WaitEitherOutcome::First
    {
        // SAFETY: Cancels the pending `ReadFile` before `buf` and `ov` leave
        // this stack frame.
        unsafe {
            CancelIoEx(pipe.handle, &raw mut ov);
        }
        event.wait_timeout(CANCEL_WAIT_MS);
        return Ok(0);
    }

    // SAFETY: Waits synchronously (`bWait = 1`) for the pending `ReadFile` on
    // `ov` to finish while `buf` and `ov` are still valid on this frame.
    let res = unsafe { GetOverlappedResult(pipe.handle, &raw mut ov, &mut read_bytes, 1) };
    if res == 0 {
        let err2 = io::Error::last_os_error();
        if is_pipe_closed_err(&err2) {
            return Ok(0);
        }
        return Err(err2);
    }
    Ok(read_bytes as usize)
}

/// Writes bytes to an overlapped named pipe and waits for completion.
pub(crate) fn write_pipe_overlapped(
    pipe: &PipeHandle,
    event: &WinEvent,
    buf: &[u8],
) -> io::Result<usize> {
    // SAFETY: `OVERLAPPED` is a POD C struct for which all-zero bits are a
    // valid initial state before assigning `hEvent`.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = event.0.0;
    let mut written: u32 = 0;

    // SAFETY: `pipe.handle` is a valid overlapped pipe handle; `buf` and `ov`
    // remain valid until synchronous completion or `GetOverlappedResult`.
    let ok = unsafe {
        WriteFile(
            pipe.handle,
            buf.as_ptr(),
            buf.len().min(u32::MAX as usize) as u32,
            &mut written,
            &raw mut ov,
        )
    };
    if ok != 0 {
        return Ok(written as usize);
    }

    let err = io::Error::last_os_error();
    if err.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
        return Err(err);
    }

    // SAFETY: Waits synchronously (`bWait = 1`) for the pending `WriteFile` on
    // `ov` to complete while `buf` and `ov` remain valid.
    let res = unsafe { GetOverlappedResult(pipe.handle, &raw mut ov, &mut written, 1) };
    if res == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(written as usize)
    }
}

fn is_pipe_closed_err(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(code)
            if code == ERROR_BROKEN_PIPE as i32
                || code == ERROR_NO_DATA as i32
                || code == ERROR_PIPE_NOT_CONNECTED as i32
    )
}
