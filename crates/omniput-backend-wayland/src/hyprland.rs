//! Hyprland-specific IPC client and dedicated measurement cursor sampler.
//!
//! Hyprland is not a wlroots protocol, so Hyprland-specific queries
//! (`cursorpos`, `j/getoption`, `j/devices`, `j/monitors`) live in this
//! dedicated module rather than the wlroots capture/emit code.
//!
//! - [`HyprlandIpcClient`] talks to `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock`
//!   (or an explicit socket path in tests).
//! - [`HyprlandMeasureThread`] is spawned **only** during an active
//!   pointer-measurement window and stopped/joined immediately afterward; it
//!   never runs on or blocks the Wayland input hot path.

use std::env;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use omniput_backend::{
    HyprlandDevicePointer, HyprlandPointerSettings, OsPointerSettings, PointerEnvironment,
    PointerMeasureTap, ScreenOutput,
};

use crate::error::WaylandError;

const IPC_TIMEOUT: Duration = Duration::from_millis(200);
const MEASURE_SAMPLE_INTERVAL: Duration = Duration::from_millis(15);

/// Synchronous client for Hyprland's command socket (`.socket.sock`).
#[derive(Debug, Clone)]
pub struct HyprlandIpcClient {
    socket_path: PathBuf,
}

impl HyprlandIpcClient {
    /// Resolves the active Hyprland IPC socket from `XDG_RUNTIME_DIR` and
    /// `HYPRLAND_INSTANCE_SIGNATURE`, returning `None` if either is unset or
    /// the socket does not exist.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR")?;
        let sig = env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
        if runtime_dir.is_empty() || sig.is_empty() {
            return None;
        }
        let path = PathBuf::from(runtime_dir)
            .join("hypr")
            .join(sig)
            .join(".socket.sock");
        path.exists().then_some(Self { socket_path: path })
    }

    /// Resolves the active Hyprland event socket (`.socket2.sock`) from
    /// `XDG_RUNTIME_DIR` and `HYPRLAND_INSTANCE_SIGNATURE`, returning `None` if
    /// either is unset or the socket does not exist.
    #[must_use]
    pub fn event_socket_path_from_env() -> Option<PathBuf> {
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR")?;
        let sig = env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
        if runtime_dir.is_empty() || sig.is_empty() {
            return None;
        }
        let path = PathBuf::from(runtime_dir)
            .join("hypr")
            .join(sig)
            .join(".socket2.sock");
        path.exists().then_some(path)
    }

    /// Creates a client targeting an explicit Unix socket path (for testing).
    #[must_use]
    pub fn with_socket_path(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    /// Returns the socket path this client connects to.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Sends one Hyprland IPC request and reads the complete response string.
    pub fn request(&self, command: &str) -> Result<String, WaylandError> {
        let mut stream = UnixStream::connect(&self.socket_path)?;
        let _ = stream.set_read_timeout(Some(IPC_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IPC_TIMEOUT));
        stream.write_all(command.as_bytes())?;
        stream.flush()?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        Ok(response)
    }

    /// Queries the current cursor position in logical desktop coordinates via `cursorpos`.
    pub fn cursor_pos(&self) -> Result<(i32, i32), WaylandError> {
        let raw = self.request("cursorpos")?;
        parse_cursorpos(&raw)
    }

    /// Reads Hyprland pointer settings (`input:sensitivity`, `input:accel_profile`,
    /// per-device overrides) and monitor layout (`j/monitors`) read-only.
    pub fn read_pointer_environment(&self) -> Result<PointerEnvironment, WaylandError> {
        let mut hypr = HyprlandPointerSettings::default();

        if let Ok(raw) = self.request("j/getoption input:sensitivity")
            && let Ok((val, is_set)) = parse_getoption_float(&raw)
        {
            hypr.sensitivity = Some(val);
            if !is_set && val == 0.0 {
                // Keep default value visible while marking sensitivity present.
                hypr.sensitivity = Some(val);
            }
        }

        if let Ok(raw) = self.request("j/getoption input:accel_profile")
            && let Ok((val, is_set)) = parse_getoption_str(&raw)
        {
            if is_set || !val.is_empty() {
                hypr.accel_profile = Some(val);
            } else {
                hypr.accel_profile = Some("default".to_string());
            }
        }

        if let Ok(raw) = self.request("j/devices")
            && let Ok(mut devs) = parse_devices(&raw)
        {
            for dev in &mut devs {
                if dev.sensitivity.is_none()
                    && let Ok(opt_raw) =
                        self.request(&format!("j/getoption device[{}]:sensitivity", dev.name))
                    && let Ok((val, is_set)) = parse_getoption_float(&opt_raw)
                    && is_set
                {
                    dev.sensitivity = Some(val);
                }
                if dev.accel_profile.is_none()
                    && let Ok(opt_raw) =
                        self.request(&format!("j/getoption device[{}]:accel_profile", dev.name))
                    && let Ok((val, is_set)) = parse_getoption_str(&opt_raw)
                    && is_set
                    && !val.is_empty()
                {
                    dev.accel_profile = Some(val);
                }
            }
            hypr.devices = devs;
        }

        let outputs = self
            .request("j/monitors")
            .and_then(|raw| parse_monitors(&raw))
            .unwrap_or_default();

        Ok(PointerEnvironment {
            settings: OsPointerSettings {
                os: "hyprland".to_string(),
                windows: None,
                hyprland: Some(hypr),
            },
            outputs,
        })
    }
}

/// Dedicated `cursorpos` polling thread active **only** during a measurement window.
///
/// Correlation strategy: samples `cursorpos` at a fixed `15 ms` cadence
/// whenever [`PointerMeasureTap::emit_seq`] advances (plus an initial baseline
/// read and a `15 ms` quiet-settle read after motion stops), pushing timestamped
/// cursor coordinates into [`PointerMeasureTap::push_position`]. Because the
/// analyzer integrates emitted counts between settled position updates and
/// totals `sum(|delta_px|) / sum(|delta_counts|)` per speed bucket, any single
/// compositor-frame lag cancels out across continuous sweeps while avoiding
/// any Hyprland IPC I/O on the Wayland input hot path.
pub struct HyprlandMeasureThread {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HyprlandMeasureThread {
    /// Spawns the dedicated `cursorpos` polling thread for `client` and `tap`.
    pub fn spawn(client: HyprlandIpcClient, tap: Arc<PointerMeasureTap>) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("omniput-hypr-measure".to_string())
            .spawn(move || {
                if let Ok((x, y)) = client.cursor_pos() {
                    tap.push_position(x, y);
                }
                let mut last_seq = tap.emit_seq();
                let mut settle_pending = false;

                while !stop_clone.load(Ordering::Acquire) {
                    thread::sleep(MEASURE_SAMPLE_INTERVAL);
                    let cur_seq = tap.emit_seq();
                    if cur_seq != last_seq {
                        last_seq = cur_seq;
                        settle_pending = true;
                        if let Ok((x, y)) = client.cursor_pos() {
                            tap.push_position(x, y);
                        }
                    } else if settle_pending {
                        settle_pending = false;
                        if let Ok((x, y)) = client.cursor_pos() {
                            tap.push_position(x, y);
                        }
                    }
                }

                // Final read on stop to capture any motion from the last tick.
                if (tap.emit_seq() != last_seq || settle_pending)
                    && let Ok((x, y)) = client.cursor_pos()
                {
                    tap.push_position(x, y);
                }
            })?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    /// Signals the polling thread to exit and joins it cleanly.
    pub fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for HyprlandMeasureThread {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// Returns `true` if a Hyprland `.socket2.sock` event line indicates a change
/// to pointer settings or monitor configuration.
#[must_use]
pub fn is_hyprland_env_event(line: &str) -> bool {
    let event_name = line.split_once(">>").map_or(line, |(name, _)| name).trim();
    matches!(
        event_name,
        "configreloaded"
            | "monitoradded"
            | "monitoraddedv2"
            | "monitorremoved"
            | "monitorremovedv2"
    )
}

/// Parses Hyprland's `cursorpos` response (e.g. `"1234, 567\n"`).
pub fn parse_cursorpos(raw: &str) -> Result<(i32, i32), WaylandError> {
    let trimmed = raw.trim();
    let (x_str, y_str) = trimmed.split_once(',').ok_or_else(|| {
        WaylandError::Keymap(format!("invalid Hyprland cursorpos response `{trimmed}`"))
    })?;
    let x = parse_coord(x_str.trim())?;
    let y = parse_coord(y_str.trim())?;
    Ok((x, y))
}

fn parse_coord(s: &str) -> Result<i32, WaylandError> {
    if let Ok(v) = s.parse::<i32>() {
        return Ok(v);
    }
    let f = s
        .parse::<f64>()
        .map_err(|_| WaylandError::Keymap(format!("invalid Hyprland coordinate `{s}`")))?;
    if !f.is_finite() {
        return Err(WaylandError::Keymap(format!(
            "non-finite Hyprland coordinate `{s}`"
        )));
    }
    Ok(f.round() as i32)
}

/// Parses a Hyprland `j/getoption` JSON response for a numeric option.
pub fn parse_getoption_float(json: &str) -> Result<(f64, bool), WaylandError> {
    let val = parse_json(json).map_err(WaylandError::Keymap)?;
    let obj = val
        .as_object()
        .ok_or_else(|| WaylandError::Keymap("expected JSON object from j/getoption".to_string()))?;
    let is_set = obj.get("set").and_then(JsonValue::as_bool).unwrap_or(false);
    let num = obj
        .get("float")
        .and_then(JsonValue::as_f64)
        .or_else(|| obj.get("int").and_then(JsonValue::as_f64))
        .ok_or_else(|| {
            WaylandError::Keymap("missing `float`/`int` field in j/getoption".to_string())
        })?;
    Ok((num, is_set))
}

/// Parses a Hyprland `j/getoption` JSON response for a string option.
pub fn parse_getoption_str(json: &str) -> Result<(String, bool), WaylandError> {
    let val = parse_json(json).map_err(WaylandError::Keymap)?;
    let obj = val
        .as_object()
        .ok_or_else(|| WaylandError::Keymap("expected JSON object from j/getoption".to_string()))?;
    let is_set = obj.get("set").and_then(JsonValue::as_bool).unwrap_or(false);
    let raw_s = obj
        .get("str")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| WaylandError::Keymap("missing `str` field in j/getoption".to_string()))?;
    let normalized = if raw_s == "[[EMPTY]]" {
        String::new()
    } else {
        raw_s.to_string()
    };
    Ok((normalized, is_set))
}

/// Parses Hyprland `j/devices` JSON and extracts pointer (`mice`) entries.
pub fn parse_devices(json: &str) -> Result<Vec<HyprlandDevicePointer>, WaylandError> {
    let val = parse_json(json).map_err(WaylandError::Keymap)?;
    let obj = val
        .as_object()
        .ok_or_else(|| WaylandError::Keymap("expected JSON object from j/devices".to_string()))?;
    let Some(mice) = obj.get("mice").and_then(JsonValue::as_array) else {
        return Ok(Vec::new());
    };

    let mut out = Vec::with_capacity(mice.len());
    for item in mice {
        let Some(dev) = item.as_object() else {
            continue;
        };
        let Some(name) = dev.get("name").and_then(JsonValue::as_str) else {
            continue;
        };
        let default_speed = dev.get("defaultSpeed").and_then(JsonValue::as_f64);
        let sensitivity = dev.get("sensitivity").and_then(JsonValue::as_f64);
        let accel_profile = dev
            .get("accelProfile")
            .or_else(|| dev.get("accel_profile"))
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty() && *s != "[[EMPTY]]")
            .map(str::to_string);

        out.push(HyprlandDevicePointer {
            name: name.to_string(),
            default_speed,
            sensitivity,
            accel_profile,
        });
    }
    Ok(out)
}

/// Parses Hyprland `j/monitors` JSON into logical [`ScreenOutput`] descriptors.
pub fn parse_monitors(json: &str) -> Result<Vec<ScreenOutput>, WaylandError> {
    let val = parse_json(json).map_err(WaylandError::Keymap)?;
    let arr = val
        .as_array()
        .ok_or_else(|| WaylandError::Keymap("expected JSON array from j/monitors".to_string()))?;

    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(m) = item.as_object() else {
            continue;
        };
        if m.get("disabled").and_then(JsonValue::as_bool) == Some(true) {
            continue;
        }
        let name = m
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or("unknown")
            .to_string();
        let x = m.get("x").and_then(JsonValue::as_i64).unwrap_or(0) as i32;
        let y = m.get("y").and_then(JsonValue::as_i64).unwrap_or(0) as i32;
        let raw_w = m.get("width").and_then(JsonValue::as_i64).unwrap_or(0) as i32;
        let raw_h = m.get("height").and_then(JsonValue::as_i64).unwrap_or(0) as i32;
        let scale = m
            .get("scale")
            .and_then(JsonValue::as_f64)
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(1.0);
        let transform = m.get("transform").and_then(JsonValue::as_i64).unwrap_or(0);
        let swaps = matches!(transform, 1 | 3 | 5 | 7);
        let (mode_w, mode_h) = if swaps {
            (raw_h, raw_w)
        } else {
            (raw_w, raw_h)
        };
        let logical_w = (f64::from(mode_w) / scale).round() as i32;
        let logical_h = (f64::from(mode_h) / scale).round() as i32;
        let primary = m
            .get("focused")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false)
            || m.get("id").and_then(JsonValue::as_i64) == Some(0);
        let dpi = (scale * 96.0).round().max(1.0) as u32;

        out.push(ScreenOutput {
            name,
            x,
            y,
            width: logical_w,
            height: logical_h,
            scale,
            dpi,
            primary,
        });
    }
    Ok(out)
}

// --- Minimal zero-dependency JSON parser ---

#[derive(Debug, Clone, PartialEq)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

struct JsonObjectRef<'a>(&'a [(String, JsonValue)]);

impl<'a> JsonObjectRef<'a> {
    fn get(&self, key: &str) -> Option<&'a JsonValue> {
        self.0.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v)
    }
}

impl JsonValue {
    fn as_object(&self) -> Option<JsonObjectRef<'_>> {
        match self {
            Self::Object(entries) => Some(JsonObjectRef(entries)),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(n) => Some(*n),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Number(n) if n.is_finite() => Some(n.round() as i64),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonValue, String> {
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b't') => self.expect_literal(b"true", JsonValue::Bool(true)),
            Some(b'f') => self.expect_literal(b"false", JsonValue::Bool(false)),
            Some(b'n') => self.expect_literal(b"null", JsonValue::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(other) => Err(format!(
                "unexpected JSON byte `{}` at {}",
                other as char, self.pos
            )),
            None => Err("unexpected end of JSON".to_string()),
        }
    }

    fn expect_literal(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("invalid JSON literal at {}", self.pos))
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, String> {
        self.pos += 1; // '{'
        let mut entries = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(entries));
        }
        loop {
            if self.peek() != Some(b'"') {
                return Err(format!("expected JSON object key at {}", self.pos));
            }
            let key = self.parse_string()?;
            if self.peek() != Some(b':') {
                return Err(format!("expected `:` after JSON key at {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            entries.push((key, val));
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(entries));
                }
                _ => {
                    return Err(format!(
                        "expected `,` or `}}` in JSON object at {}",
                        self.pos
                    ));
                }
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsonValue, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err(format!("expected `,` or `]` in JSON array at {}", self.pos)),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1; // '"'
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            if b == b'"' {
                return Ok(out);
            }
            if b == b'\\' {
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| "unterminated JSON escape".to_string())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = self
                            .bytes
                            .get(self.pos..self.pos + 4)
                            .ok_or_else(|| "short \\u escape in JSON".to_string())?;
                        self.pos += 4;
                        let hex_str = std::str::from_utf8(hex)
                            .map_err(|_| "invalid utf8 in \\u escape".to_string())?;
                        let code = u32::from_str_radix(hex_str, 16)
                            .map_err(|_| "invalid hex in \\u escape".to_string())?;
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                    other => return Err(format!("invalid JSON escape \\{}", other as char)),
                }
            } else if b < 0x80 {
                out.push(b as char);
            } else {
                // Multi-byte UTF-8 sequence starting at `self.pos - 1`.
                let start = self.pos - 1;
                let rest = std::str::from_utf8(&self.bytes[start..])
                    .map_err(|_| "invalid UTF-8 in JSON string".to_string())?;
                let ch = rest
                    .chars()
                    .next()
                    .ok_or_else(|| "empty UTF-8 char".to_string())?;
                self.pos = start + ch.len_utf8();
                out.push(ch);
            }
        }
        Err("unterminated JSON string".to_string())
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid UTF-8 in JSON number".to_string())?;
        let n = s
            .parse::<f64>()
            .map_err(|_| format!("invalid JSON number `{s}`"))?;
        Ok(JsonValue::Number(n))
    }
}

fn parse_json(input: &str) -> Result<JsonValue, String> {
    let mut parser = JsonParser::new(input);
    let val = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(format!("trailing JSON content at {}", parser.pos));
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn parses_captured_cursorpos_responses() {
        assert_eq!(parse_cursorpos("1234, 567\n").unwrap(), (1234, 567));
        assert_eq!(parse_cursorpos("-120,450").unwrap(), (-120, 450));
        assert_eq!(parse_cursorpos("960.4, 539.6\n").unwrap(), (960, 540));
        assert!(parse_cursorpos("not-a-pos").is_err());
    }

    #[test]
    fn parses_captured_getoption_responses() {
        let sens = r#"{
            "option": "input:sensitivity",
            "float": -0.35,
            "set": true
        }"#;
        assert_eq!(parse_getoption_float(sens).unwrap(), (-0.35, true));

        let prof = r#"{
            "option": "input:accel_profile",
            "str": "flat",
            "set": true
        }"#;
        assert_eq!(
            parse_getoption_str(prof).unwrap(),
            ("flat".to_string(), true)
        );

        let empty_prof = r#"{
            "option": "input:accel_profile",
            "str": "[[EMPTY]]",
            "set": false
        }"#;
        assert_eq!(
            parse_getoption_str(empty_prof).unwrap(),
            (String::new(), false)
        );
    }

    #[test]
    fn parses_captured_devices_and_monitors_responses() {
        let devices_json = r#"{
            "mice": [
                {
                    "address": "0x55d8c12a3010",
                    "name": "logitech-g-pro-x-superlight",
                    "defaultSpeed": 0.0,
                    "scrollFactor": 1.0
                },
                {
                    "address": "0x55d8c12a3920",
                    "name": "elan-touchpad",
                    "defaultSpeed": 0.25,
                    "sensitivity": -0.2,
                    "accelProfile": "adaptive"
                }
            ],
            "keyboards": []
        }"#;
        let devs = parse_devices(devices_json).unwrap();
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].name, "logitech-g-pro-x-superlight");
        assert_eq!(devs[0].default_speed, Some(0.0));
        assert_eq!(devs[0].sensitivity, None);
        assert_eq!(devs[1].name, "elan-touchpad");
        assert_eq!(devs[1].default_speed, Some(0.25));
        assert_eq!(devs[1].sensitivity, Some(-0.2));
        assert_eq!(devs[1].accel_profile.as_deref(), Some("adaptive"));

        let monitors_json = r#"[
            {
                "id": 0,
                "name": "DP-1",
                "width": 2560,
                "height": 1440,
                "x": 0,
                "y": 0,
                "scale": 1.25,
                "transform": 0,
                "focused": true,
                "disabled": false
            },
            {
                "id": 1,
                "name": "HDMI-A-1",
                "width": 1920,
                "height": 1080,
                "x": 2048,
                "y": 0,
                "scale": 1.0,
                "transform": 1,
                "focused": false,
                "disabled": false
            }
        ]"#;
        let mons = parse_monitors(monitors_json).unwrap();
        assert_eq!(mons.len(), 2);
        assert_eq!(mons[0].name, "DP-1");
        assert_eq!(mons[0].width, 2048);
        assert_eq!(mons[0].height, 1152);
        assert_eq!(mons[0].dpi, 120);
        assert!(mons[0].primary);
        assert_eq!(mons[1].name, "HDMI-A-1");
        // transform 1 swaps 1920x1080 -> 1080x1920
        assert_eq!(mons[1].width, 1080);
        assert_eq!(mons[1].height, 1920);
        assert!(!mons[1].primary);
    }

    #[test]
    fn ipc_client_talks_to_fake_unix_socket() {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let sock_path = std::env::temp_dir().join(format!(
            "omniput-hypr-test-{}-{}.sock",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let srv = thread::spawn(move || {
            for stream in listener.incoming().take(7) {
                let mut stream = stream.unwrap();
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let mut buf = [0u8; 256];
                let n = stream.read(&mut buf).unwrap();
                let req = std::str::from_utf8(&buf[..n]).unwrap();
                let reply = match req {
                    "cursorpos" => "842, 319\n",
                    "j/getoption input:sensitivity" => {
                        r#"{"option":"input:sensitivity","float":0.15,"set":true}"#
                    }
                    "j/getoption input:accel_profile" => {
                        r#"{"option":"input:accel_profile","str":"flat","set":true}"#
                    }
                    "j/devices" => r#"{"mice":[{"name":"test-mouse","defaultSpeed":0.0}]}"#,
                    "j/monitors" => {
                        r#"[{"id":0,"name":"DP-1","width":1920,"height":1080,"x":0,"y":0,"scale":1.0,"transform":0,"focused":true}]"#
                    }
                    _ => r#"{"option":"unknown","float":0.0,"set":false}"#,
                };
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });

        let client = HyprlandIpcClient::with_socket_path(sock_path.clone());
        assert_eq!(client.cursor_pos().unwrap(), (842, 319));
        let env = client.read_pointer_environment().unwrap();
        assert_eq!(env.settings.os, "hyprland");
        let hypr = env.settings.hyprland.unwrap();
        assert_eq!(hypr.sensitivity, Some(0.15));
        assert_eq!(hypr.accel_profile.as_deref(), Some("flat"));
        assert_eq!(hypr.devices.len(), 1);
        assert_eq!(hypr.devices[0].name, "test-mouse");
        assert_eq!(env.outputs.len(), 1);
        assert_eq!(env.outputs[0].width, 1920);

        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn filters_hyprland_socket2_env_events() {
        assert!(is_hyprland_env_event("configreloaded>>"));
        assert!(is_hyprland_env_event("monitoradded>>DP-1"));
        assert!(is_hyprland_env_event("monitoraddedv2>>1,DP-1,Dell"));
        assert!(is_hyprland_env_event("monitorremoved>>HDMI-A-1"));
        assert!(is_hyprland_env_event("monitorremovedv2>>2,HDMI-A-1,LG"));
        assert!(!is_hyprland_env_event("activewindow>>kitty,zsh"));
        assert!(!is_hyprland_env_event("workspace>>2"));
        assert!(!is_hyprland_env_event("focusedmon>>DP-1,2"));
    }
}
