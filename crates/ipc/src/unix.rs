//! Unix domain socket IPC transport with per-user directory (`0o700`) and
//! socket (`0o600`) permissions.

use std::fs;
use std::io::ErrorKind;
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::endpoint::{IpcEndpoint, IpcError};
use crate::framing::{IpcFrameError, read_ipc_frame_bytes};
use crate::server::{AcceptedClient, ClientCloser};

pub(crate) type ReaderCloser = Box<dyn Fn() + Send + Sync>;

pub(crate) struct UnixFrameReader {
    stream: UnixStream,
}

impl UnixFrameReader {
    pub(crate) fn read_frame(&mut self, buf: &mut Vec<u8>) -> Result<bool, IpcFrameError> {
        read_ipc_frame_bytes(&mut self.stream, buf)
    }
}

pub(crate) struct UnixIpcListener {
    path: PathBuf,
    listener: UnixListener,
    stop: Arc<AtomicBool>,
}

impl UnixIpcListener {
    pub(crate) fn bind(endpoint: &IpcEndpoint) -> Result<Self, IpcError> {
        let path = endpoint.as_path().to_path_buf();
        let parent = path.parent().ok_or_else(|| {
            IpcError::EndpointUnavailable(format!("IPC path `{}` has no parent", path.display()))
        })?;
        ensure_user_only_dir(parent)?;

        if path.exists() {
            match UnixStream::connect(&path) {
                Ok(_) => return Err(IpcError::AlreadyRunning(path.display().to_string())),
                Err(_) => {
                    let _ = fs::remove_file(&path);
                }
            }
        }

        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;

        Ok(Self {
            path,
            listener,
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    pub(crate) fn shutdown_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        let stop = Arc::clone(&self.stop);
        let path = self.path.clone();
        Arc::new(move || {
            stop.store(true, Ordering::Release);
            // Wake blocking `UnixListener::accept()` without polling.
            let _ = UnixStream::connect(&path);
            let _ = fs::remove_file(&path);
        })
    }

    pub(crate) fn accept(
        &self,
    ) -> Result<Option<AcceptedClient<UnixFrameReader, UnixStream>>, IpcError> {
        match self.listener.accept() {
            Ok((stream, _)) => {
                if self.stop.load(Ordering::Acquire) {
                    let _ = stream.shutdown(Shutdown::Both);
                    return Ok(None);
                }
                let writer = stream.try_clone()?;
                let shutdown_handle = stream.try_clone()?;
                let closer: ClientCloser = Box::new(move || {
                    let _ = shutdown_handle.shutdown(Shutdown::Both);
                });
                Ok(Some((UnixFrameReader { stream }, writer, closer)))
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => {
                if self.stop.load(Ordering::Acquire) {
                    Ok(None)
                } else {
                    self.accept()
                }
            }
            Err(err) => Err(IpcError::Io(err)),
        }
    }
}

impl Drop for UnixIpcListener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) fn connect(
    path: &Path,
) -> Result<(UnixFrameReader, UnixStream, ReaderCloser), IpcError> {
    let stream = UnixStream::connect(path)?;
    let writer = stream.try_clone()?;
    let shutdown_handle = stream.try_clone()?;
    let closer: ReaderCloser = Box::new(move || {
        let _ = shutdown_handle.shutdown(Shutdown::Both);
    });
    Ok((UnixFrameReader { stream }, writer, closer))
}

fn ensure_user_only_dir(dir: &Path) -> Result<(), IpcError> {
    if !dir.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)?;
    } else {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
