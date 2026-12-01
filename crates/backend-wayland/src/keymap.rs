//! Safe XKB keymap reading, `memfd` creation, and off-hot-path modifier
//! tracking via `xkbcommon`.

use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::os::unix::io::OwnedFd;

use memfd::{FileSeal, Memfd, MemfdOptions};
use omniput_proto::{KeyCode, KeyState};
use xkbcommon::xkb;

use crate::error::WaylandError;
use crate::math::EvdevBitset;

/// Upper bound for a compositor-provided XKB keymap file (16 MiB).
const MAX_KEYMAP_BYTES: usize = 16 * 1024 * 1024;

/// Wayland XKB keycodes add `8` to Linux evdev `KEY_*` codes.
const EVDEV_TO_XKB_OFFSET: u32 = 8;

/// Reads a `wl_keyboard::keymap` file descriptor into a NUL-stripped UTF-8
/// keymap string without using `mmap` or `unsafe`.
///
/// Uses `FileExt::read_exact_at` (`pread`) at offset `0`, which works even on
/// sealed `memfd` descriptors where `MAP_SHARED` would fail, and falls back to
/// sequential `read_exact` if the fd is non-seekable.
pub fn read_keymap_fd(fd: OwnedFd, size: u32) -> Result<String, WaylandError> {
    let size = size as usize;
    if size == 0 || size > MAX_KEYMAP_BYTES {
        return Err(WaylandError::Keymap(format!(
            "keymap size {size} is outside valid bounds (1..={MAX_KEYMAP_BYTES})"
        )));
    }

    let mut file = std::fs::File::from(fd);
    let mut buf = vec![0u8; size];
    if let Err(err) = file.read_exact_at(&mut buf, 0) {
        if err.raw_os_error() == Some(29) {
            // ESPIPE: non-seekable fd fallback
            file.read_exact(&mut buf)?;
        } else {
            return Err(err.into());
        }
    }

    while buf.last() == Some(&0) {
        buf.pop();
    }

    String::from_utf8(buf)
        .map_err(|err| WaylandError::Keymap(format!("keymap is not valid UTF-8: {err}")))
}

/// Creates a sealed (when supported) anonymous `memfd` containing `keymap_str`
/// with a trailing NUL terminator, ready to pass to `zwp_virtual_keyboard_v1::keymap`.
pub fn create_keymap_memfd(keymap_str: &str) -> Result<(Memfd, u32), WaylandError> {
    let mfd = MemfdOptions::new()
        .allow_sealing(true)
        .create("omniput-keymap")
        .map_err(|err| WaylandError::Keymap(format!("memfd_create failed: {err}")))?;

    let mut bytes = Vec::with_capacity(keymap_str.len() + 1);
    bytes.extend_from_slice(keymap_str.as_bytes());
    bytes.push(0);

    let total_len = u32::try_from(bytes.len())
        .map_err(|_| WaylandError::Keymap("keymap exceeds u32 size limit".into()))?;

    let mut file = mfd.as_file();
    file.write_all(&bytes)?;
    file.seek(SeekFrom::Start(0))?;

    // Best-effort sealing so the compositor can safely MAP_PRIVATE without mutation concerns.
    let _ = mfd.add_seals(&[
        FileSeal::SealShrink,
        FileSeal::SealGrow,
        FileSeal::SealWrite,
    ]);

    Ok((mfd, total_len))
}

/// Serialized XKB modifier and layout state sent via `zwp_virtual_keyboard_v1::modifiers`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModifierState {
    pub depressed: u32,
    pub latched: u32,
    pub locked: u32,
    pub group: u32,
}

/// Tracks the virtual keyboard's XKB keymap, held keys, and serialized modifier
/// state.
///
/// Key transitions are kept strictly 1:1 balanced (`Press` only enters XKB when
/// not already held; `Release` only enters XKB when currently held) so
/// `xkb_state` never drifts out of sync with the compositor.
pub struct XkbTracker {
    context: xkb::Context,
    keymap: xkb::Keymap,
    state: xkb::State,
    keymap_source: String,
    held_keys: EvdevBitset,
}

impl XkbTracker {
    /// Initializes a tracker using a default `"us"` RMLVO XKB keymap as fallback
    /// until the seat's actual `wl_keyboard::keymap` arrives.
    pub fn new_default() -> Result<Self, WaylandError> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            "us",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| {
            WaylandError::Keymap("failed to compile fallback default `us` keymap".into())
        })?;
        let keymap_source = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        let state = xkb::State::new(&keymap);
        Ok(Self {
            context,
            keymap,
            state,
            keymap_source,
            held_keys: EvdevBitset::new(),
        })
    }

    /// Initializes a tracker from a NUL-stripped XKB text v1 keymap string.
    pub fn from_keymap_str(keymap_str: String) -> Result<Self, WaylandError> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_string(
            &context,
            keymap_str.clone(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| WaylandError::Keymap("libxkbcommon rejected keymap string".into()))?;
        let state = xkb::State::new(&keymap);
        Ok(Self {
            context,
            keymap,
            state,
            keymap_source: keymap_str,
            held_keys: EvdevBitset::new(),
        })
    }

    /// Returns the current NUL-stripped XKB keymap text.
    #[must_use]
    pub fn keymap_str(&self) -> &str {
        &self.keymap_source
    }

    /// Replaces the keymap if `keymap_str` differs from the current one,
    /// re-applying any currently held keys so modifier tracking remains valid.
    ///
    /// Returns `Ok(true)` if the keymap actually changed and the caller should
    /// re-upload it to `zwp_virtual_keyboard_v1`.
    pub fn update_keymap(&mut self, keymap_str: String) -> Result<bool, WaylandError> {
        if keymap_str == self.keymap_source {
            return Ok(false);
        }
        let keymap = xkb::Keymap::new_from_string(
            &self.context,
            keymap_str.clone(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| {
            WaylandError::Keymap("libxkbcommon rejected updated keymap string".into())
        })?;

        let mut new_state = xkb::State::new(&keymap);
        self.held_keys.for_each(|raw| {
            let xkb_key = xkb::Keycode::new(u32::from(raw) + EVDEV_TO_XKB_OFFSET);
            new_state.update_key(xkb_key, xkb::KeyDirection::Down);
        });

        self.keymap = keymap;
        self.state = new_state;
        self.keymap_source = keymap_str;
        Ok(true)
    }

    /// Updates held key state and XKB state for a key transition.
    ///
    /// Returns `Some(ModifierState)` if the physical key state changed and the
    /// caller should send `key` + `modifiers` to the virtual keyboard, or
    /// `None` if it was a redundant press/release (e.g., already held or already released).
    pub fn transition_key(&mut self, code: KeyCode, state: KeyState) -> Option<ModifierState> {
        let raw = code.raw();
        let changed = match state {
            KeyState::Press => self.held_keys.insert(raw),
            KeyState::Release => self.held_keys.remove(raw),
        };
        if !changed {
            return None;
        }

        let xkb_key = xkb::Keycode::new(u32::from(raw) + EVDEV_TO_XKB_OFFSET);
        let dir = match state {
            KeyState::Press => xkb::KeyDirection::Down,
            KeyState::Release => xkb::KeyDirection::Up,
        };
        self.state.update_key(xkb_key, dir);
        Some(self.modifiers())
    }

    /// Releases every currently held key, invoking `on_release(code)` for each
    /// released key and returning the final [`ModifierState`].
    pub fn release_all_keys(
        &mut self,
        mut on_release: impl FnMut(KeyCode),
    ) -> Option<ModifierState> {
        if self.held_keys.is_empty() {
            return None;
        }
        let snapshot = self.held_keys;
        snapshot.for_each(|raw| {
            let xkb_key = xkb::Keycode::new(u32::from(raw) + EVDEV_TO_XKB_OFFSET);
            self.state.update_key(xkb_key, xkb::KeyDirection::Up);
            on_release(KeyCode::from_raw(raw));
        });
        self.held_keys.clear();
        Some(self.modifiers())
    }

    /// Returns the current serialized modifier and layout state.
    #[must_use]
    pub fn modifiers(&self) -> ModifierState {
        ModifierState {
            depressed: self.state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            latched: self.state.serialize_mods(xkb::STATE_MODS_LATCHED),
            locked: self.state.serialize_mods(xkb::STATE_MODS_LOCKED),
            group: self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        }
    }

    /// Returns `true` if `code` is currently held.
    #[must_use]
    pub fn is_held(&self, code: KeyCode) -> bool {
        self.held_keys.contains(code.raw())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::io::AsFd;

    #[test]
    fn xkb_tracker_tracks_shift_modifier_and_release_all() {
        let mut tracker = XkbTracker::new_default().expect("default us keymap compiles");
        assert_eq!(tracker.modifiers().depressed, 0);

        let mods_down = tracker
            .transition_key(KeyCode::LEFT_SHIFT, KeyState::Press)
            .expect("initial press transitions");
        assert_ne!(mods_down.depressed, 0, "Shift should set depressed mod bit");

        // Duplicate press is ignored so xkb_state stays balanced.
        assert!(
            tracker
                .transition_key(KeyCode::LEFT_SHIFT, KeyState::Press)
                .is_none()
        );

        let mut released = Vec::new();
        let final_mods = tracker
            .release_all_keys(|code| released.push(code))
            .expect("had held keys");
        assert_eq!(released, vec![KeyCode::LEFT_SHIFT]);
        assert_eq!(final_mods.depressed, 0);
        assert!(!tracker.is_held(KeyCode::LEFT_SHIFT));
    }

    #[test]
    fn keymap_memfd_round_trips_through_read_keymap_fd() {
        let tracker = XkbTracker::new_default().unwrap();
        let (mfd, size) = create_keymap_memfd(tracker.keymap_str()).unwrap();
        let owned = mfd.as_file().as_fd().try_clone_to_owned().unwrap();
        let read_back = read_keymap_fd(owned, size).unwrap();
        assert_eq!(read_back, tracker.keymap_str());
    }

    #[test]
    fn updating_identical_keymap_is_noop() {
        let mut tracker = XkbTracker::new_default().unwrap();
        let same = tracker.keymap_str().to_owned();
        assert!(!tracker.update_keymap(same).unwrap());
    }
}
