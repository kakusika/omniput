//! Windows Named Pipe IPC transport built in safe Rust atop [`crate::sys`].

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::endpoint::{IpcEndpoint, IpcError};
use crate::framing::{IpcFrameError, read_ipc_frame_bytes};
use crate::server::{AcceptedClient, ClientCloser};
use crate::sys::{
    CreatePipeError, PipeHandle, WinEvent, connect_named_pipe_overlapped, create_named_pipe,
    open_named_pipe, read_pipe_overlapped, write_pipe_overlapped,
};

const PIPE_BUFFER_BYTES: u32 = 64 * 1024;

pub(crate) type ReaderCloser = Box<dyn Fn() + Send + Sync>;

pub(crate) fn default_pipe_name() -> String {
    let user = std::env::var("USERNAME")
        .unwrap_or_else(|_| "user".to_string())
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    format!(r"\\.\pipe\omniput-ipc-{user}")
}

fn normalize_pipe_name(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if raw.starts_with(r"\\.\pipe\") || raw.starts_with("//./pipe/") {
        raw.replace('/', "\\")
    } else {
        let leaf = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("omniput-ipc");
        format!(r"\\.\pipe\{leaf}")
    }
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn create_pipe_instance(name_wide: &[u16], first: bool) -> Result<PipeHandle, IpcError> {
    match create_named_pipe(name_wide, first, PIPE_BUFFER_BYTES) {
        Ok(pipe) => Ok(pipe),
        Err(CreatePipeError::AlreadyRunning) => Err(IpcError::AlreadyRunning(
            String::from_utf16_lossy(&name_wide[..name_wide.len().saturating_sub(1)]),
        )),
        Err(CreatePipeError::Io(err)) => Err(IpcError::Io(err)),
    }
}

pub(crate) struct PipeFrameReader {
    pipe: Arc<PipeHandle>,
    event: WinEvent,
    stop_event: Arc<WinEvent>,
}

impl Read for PipeFrameReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        read_pipe_overlapped(&self.pipe, &self.event, Some(&self.stop_event), buf)
    }
}

impl PipeFrameReader {
    pub(crate) fn read_frame(&mut self, buf: &mut Vec<u8>) -> Result<bool, IpcFrameError> {
        read_ipc_frame_bytes(self, buf)
    }
}

pub(crate) struct PipeFrameWriter {
    pipe: Arc<PipeHandle>,
    event: WinEvent,
}

impl Write for PipeFrameWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write_pipe_overlapped(&self.pipe, &self.event, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) struct PipeIpcListener {
    name_wide: Vec<u16>,
    first_pipe: Mutex<Option<PipeHandle>>,
    stop: Arc<AtomicBool>,
    stop_event: Arc<WinEvent>,
}

impl PipeIpcListener {
    pub(crate) fn bind(endpoint: &IpcEndpoint) -> Result<Self, IpcError> {
        let name = normalize_pipe_name(endpoint.as_path());
        let name_wide = to_wide_nul(&name);
        let first = create_pipe_instance(&name_wide, true)?;
        let stop_event = Arc::new(WinEvent::new_manual_reset()?);
        Ok(Self {
            name_wide,
            first_pipe: Mutex::new(Some(first)),
            stop: Arc::new(AtomicBool::new(false)),
            stop_event,
        })
    }

    pub(crate) fn shutdown_handle(&self) -> Arc<dyn Fn() + Send + Sync> {
        let stop = Arc::clone(&self.stop);
        let stop_event = Arc::clone(&self.stop_event);
        Arc::new(move || {
            stop.store(true, Ordering::Release);
            stop_event.signal();
        })
    }

    pub(crate) fn accept(
        &self,
    ) -> Result<Option<AcceptedClient<PipeFrameReader, PipeFrameWriter>>, IpcError> {
        if self.stop.load(Ordering::Acquire) {
            return Ok(None);
        }

        let pipe = match self.first_pipe.lock().unwrap().take() {
            Some(p) => p,
            None => create_pipe_instance(&self.name_wide, false)?,
        };

        let connect_event = WinEvent::new_manual_reset()?;
        if !connect_named_pipe_overlapped(&pipe, &connect_event, &self.stop_event)?
            || self.stop.load(Ordering::Acquire)
        {
            return Ok(None);
        }

        let shared = Arc::new(pipe);
        let reader_stop = Arc::new(WinEvent::new_manual_reset()?);
        let closer_ref = Arc::clone(&reader_stop);
        let closer: ClientCloser = Box::new(move || {
            closer_ref.signal();
        });
        let reader = PipeFrameReader {
            pipe: Arc::clone(&shared),
            event: WinEvent::new_manual_reset()?,
            stop_event: reader_stop,
        };
        let writer = PipeFrameWriter {
            pipe: shared,
            event: WinEvent::new_manual_reset()?,
        };
        Ok(Some((reader, writer, closer)))
    }
}

pub(crate) fn connect(
    path: &Path,
) -> Result<(PipeFrameReader, PipeFrameWriter, ReaderCloser), IpcError> {
    let name = normalize_pipe_name(path);
    let name_wide = to_wide_nul(&name);
    let pipe = Arc::new(open_named_pipe(&name_wide)?);
    let stop_event = Arc::new(WinEvent::new_manual_reset()?);
    let closer_ref = Arc::clone(&stop_event);
    let closer: ReaderCloser = Box::new(move || {
        closer_ref.signal();
    });
    let reader = PipeFrameReader {
        pipe: Arc::clone(&pipe),
        event: WinEvent::new_manual_reset()?,
        stop_event,
    };
    let writer = PipeFrameWriter {
        pipe,
        event: WinEvent::new_manual_reset()?,
    };
    Ok((reader, writer, closer))
}
