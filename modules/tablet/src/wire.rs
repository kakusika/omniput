//! Pen samples on their way to `omniput-tablet` on another PC.
//!
//! They travel as module messages, which arrive in order and are repeated when
//! lost, so a stroke never has gaps. One message carries all samples that came
//! in while the previous one was being sent. Fields are little-endian.

const FORMAT: u8 = crate::config::TABLET_PROTOCOL_VERSION as u8;

const SAMPLE_LEN: usize = 14;
const HEADER_LEN: usize = 5;

/// Samples that fit into one message.
pub const MAX_SAMPLES: usize =
    (omniput_module_sdk::MAX_MODULE_MESSAGE_BYTES - HEADER_LEN - 255) / SAMPLE_LEN;

/// State of the pen at one moment. The default is a pen out of range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PenSample {
    /// Position in the target display: `0` is its left or top border, `u32::MAX`
    /// the opposite one. Finer than any pixel.
    pub x: u32,
    pub y: u32,
    /// Share of full pressure, `0..=u16::MAX`.
    pub pressure: u16,
    /// Hundredths of a degree, positive to the right and towards the user.
    pub tilt_x: i16,
    pub tilt_y: i16,
    pub buttons: PenButtons,
}

impl PenSample {
    /// Position across the display, `0.0..=1.0`.
    pub fn x_share(&self) -> f64 {
        f64::from(self.x) / f64::from(u32::MAX)
    }

    /// Position down the display, `0.0..=1.0`.
    pub fn y_share(&self) -> f64 {
        f64::from(self.y) / f64::from(u32::MAX)
    }
}

/// What touches or is pressed, one bit each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PenButtons(pub u16);

impl PenButtons {
    pub const IN_RANGE: Self = Self(1);
    pub const TIP: Self = Self(1 << 1);
    pub const ERASER: Self = Self(1 << 2);
    pub const BARREL_1: Self = Self(1 << 3);
    pub const BARREL_2: Self = Self(1 << 4);

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[cfg(any(target_os = "linux", test))]
    pub const fn with(self, other: Self, on: bool) -> Self {
        Self(if on {
            self.0 | other.0
        } else {
            self.0 & !other.0
        })
    }
}

/// What one PC tells the other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// Samples for one display of the receiving PC, oldest first. Without
    /// samples it announces a pen, so that the display can be pointed out.
    Pen {
        display: String,
        samples: Vec<PenSample>,
    },
    /// The sender of this message cannot let the other's pen draw.
    Refused,
}

const KIND_PEN: u8 = 0;
const KIND_REFUSED: u8 = 1;

impl Message {
    /// `None` if the display name or the number of samples does not fit.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let (kind, display, samples) = match self {
            Self::Pen { display, samples } => (KIND_PEN, display.as_str(), samples.as_slice()),
            Self::Refused => (KIND_REFUSED, "", [].as_slice()),
        };
        let name_len = u8::try_from(display.len()).ok()?;
        if samples.len() > MAX_SAMPLES {
            return None;
        }
        let count = u16::try_from(samples.len()).ok()?;
        let mut out = Vec::with_capacity(HEADER_LEN + display.len() + samples.len() * SAMPLE_LEN);
        out.extend([FORMAT, kind, name_len]);
        out.extend(count.to_le_bytes());
        out.extend(display.as_bytes());
        for s in samples {
            // The lowest byte of a position is far below what any tablet
            // resolves; leaving it out keeps a sample at 14 bytes.
            out.extend(&s.x.to_le_bytes()[1..]);
            out.extend(&s.y.to_le_bytes()[1..]);
            out.extend(s.pressure.to_le_bytes());
            out.extend(s.tilt_x.to_le_bytes());
            out.extend(s.tilt_y.to_le_bytes());
            out.extend(s.buttons.0.to_le_bytes());
        }
        Some(out)
    }

    /// `None` for anything that is not exactly one message of this format.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (header, rest) = bytes.split_at_checked(HEADER_LEN)?;
        let &[format, kind, name_len, count_low, count_high] = header else {
            return None;
        };
        if format != FORMAT {
            return None;
        }
        let count = usize::from(u16::from_le_bytes([count_low, count_high]));
        let (name, body) = rest.split_at_checked(usize::from(name_len))?;
        if body.len() != count * SAMPLE_LEN {
            return None;
        }
        match kind {
            KIND_REFUSED if rest.is_empty() => return Some(Self::Refused),
            KIND_PEN => {}
            _ => return None,
        }
        let position = |b: &[u8]| {
            let v = u32::from_le_bytes([0, b[0], b[1], b[2]]);
            // Fill the omitted byte so that the far border stays the far border.
            v | (v >> 24)
        };
        let word = |b: &[u8]| [b[0], b[1]];
        Some(Self::Pen {
            display: std::str::from_utf8(name).ok()?.to_string(),
            samples: body
                .as_chunks::<SAMPLE_LEN>()
                .0
                .iter()
                .map(|b| PenSample {
                    x: position(&b[0..3]),
                    y: position(&b[3..6]),
                    pressure: u16::from_le_bytes(word(&b[6..8])),
                    tilt_x: i16::from_le_bytes(word(&b[8..10])),
                    tilt_y: i16::from_le_bytes(word(&b[10..12])),
                    buttons: PenButtons(u16::from_le_bytes(word(&b[12..14]))),
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(x: u32) -> PenSample {
        PenSample {
            x,
            y: u32::MAX,
            pressure: 40_000,
            tilt_x: -4500,
            tilt_y: 9000,
            buttons: PenButtons::IN_RANGE.with(PenButtons::TIP, true),
        }
    }

    fn pen(display: &str, samples: Vec<PenSample>) -> Message {
        Message::Pen {
            display: display.into(),
            samples,
        }
    }

    #[test]
    fn a_full_message_fits_and_arrives_unchanged() {
        let message = pen(&"d".repeat(255), vec![sample(0); MAX_SAMPLES]);
        let bytes = message.encode().unwrap();
        assert!(bytes.len() <= omniput_module_sdk::MAX_MODULE_MESSAGE_BYTES);
        assert_eq!(Message::decode(&bytes), Some(message));
        assert!(
            pen("d", vec![sample(0); MAX_SAMPLES + 1])
                .encode()
                .is_none()
        );
        let refused = Message::Refused.encode().unwrap();
        assert_eq!(Message::decode(&refused), Some(Message::Refused));
    }

    #[test]
    fn positions_keep_far_more_detail_than_a_pixel() {
        for x in [0, 1 << 20, 0x1234_5678, 0x8000_0000, u32::MAX] {
            let bytes = pen(r"\\.\DISPLAY1", vec![sample(x)]).encode().unwrap();
            let Some(Message::Pen { samples, .. }) = Message::decode(&bytes) else {
                panic!("not a pen message");
            };
            // A thousandth of a pixel on an 8K display is 559.
            assert!(samples[0].x.abs_diff(x) < 256, "{x} -> {}", samples[0].x);
        }
    }

    #[test]
    fn malformed_messages_are_refused() {
        let good = pen("DP-1", vec![sample(1)]).encode().unwrap();
        for end in 0..good.len() {
            assert_eq!(Message::decode(&good[..end]), None);
        }
        let mut long = good.clone();
        long.push(0);
        assert_eq!(Message::decode(&long), None);
        for changed in [0, 1] {
            let mut other = good.clone();
            other[changed] = 99;
            assert_eq!(Message::decode(&other), None);
        }
    }

    #[test]
    fn a_default_sample_is_a_lifted_pen() {
        let buttons = PenSample::default().buttons;
        assert!(!buttons.contains(PenButtons::IN_RANGE) && !buttons.contains(PenButtons::TIP));
        let both = PenButtons::TIP.with(PenButtons::BARREL_1, true);
        assert_eq!(both.with(PenButtons::TIP, false), PenButtons::BARREL_1);
    }
}
