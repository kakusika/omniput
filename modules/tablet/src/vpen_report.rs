//! Reports of the virtual pen driver; see `drivers/windows-vpen/report.h`.

use crate::wire::{PenButtons, PenSample};

const REPORT_ID_FEED: u8 = 2;
const PRESSURE_MAX: u32 = 8191;

const TIP: u8 = 1;
const BARREL: u8 = 1 << 1;
const INVERT: u8 = 1 << 2;
const ERASER: u8 = 1 << 3;
const IN_RANGE: u8 = 1 << 4;
const SECOND_BARREL: u8 = 1 << 5;

pub const REPORT_LEN: usize = 12;

/// Part of the desktop the pen device is mapped to, in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PenArea {
    pub left: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
}

/// The report for `sample` at the desktop position `(x, y)`.
pub fn report(sample: &PenSample, (x, y): (f64, f64), area: PenArea) -> [u8; REPORT_LEN] {
    let has = |button| sample.buttons.contains(button);
    let touches = has(PenButtons::TIP);
    let turned = has(PenButtons::ERASER);
    let switches = [
        (TIP, touches && !turned),
        (BARREL, has(PenButtons::BARREL_1)),
        (INVERT, turned),
        (ERASER, touches && turned),
        (IN_RANGE, has(PenButtons::IN_RANGE)),
        (SECOND_BARREL, has(PenButtons::BARREL_2)),
    ]
    .into_iter()
    .filter(|(_, on)| *on)
    .fold(0, |all, (bit, _)| all | bit);

    let axis = |v: f64, start: f64, length: f64| {
        ((v - start) / length * f64::from(u16::MAX))
            .round()
            .clamp(0.0, f64::from(u16::MAX)) as u16
    };
    let pressure = (u32::from(sample.pressure) * PRESSURE_MAX / u32::from(u16::MAX)) as u16;
    let fields = [
        axis(x, area.left, area.width).to_le_bytes(),
        axis(y, area.top, area.height).to_le_bytes(),
        pressure.to_le_bytes(),
        sample.tilt_x.to_le_bytes(),
        sample.tilt_y.to_le_bytes(),
    ];
    let mut out = [0; REPORT_LEN];
    out[0] = REPORT_ID_FEED;
    out[1] = switches;
    for (slot, field) in out[2..].chunks_mut(2).zip(fields) {
        slot.copy_from_slice(&field);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: PenArea = PenArea {
        left: -1920.0,
        top: 0.0,
        width: 1920.0,
        height: 1080.0,
    };

    fn sample(buttons: &[PenButtons]) -> PenSample {
        PenSample {
            pressure: u16::MAX,
            tilt_x: -100,
            buttons: buttons
                .iter()
                .fold(PenButtons::IN_RANGE, |all, &b| all.with(b, true)),
            ..PenSample::default()
        }
    }

    #[test]
    fn fields_are_scaled_to_the_mapped_display() {
        let r = report(&sample(&[PenButtons::TIP]), (-960.0, 1080.0), AREA);
        assert_eq!(r[..2], [REPORT_ID_FEED, TIP | IN_RANGE]);
        assert_eq!(u16::from_le_bytes([r[2], r[3]]), 32768);
        assert_eq!(u16::from_le_bytes([r[4], r[5]]), u16::MAX);
        assert_eq!(u16::from_le_bytes([r[6], r[7]]), 8191);
        assert_eq!(i16::from_le_bytes([r[8], r[9]]), -100);
        // Outside the mapped display it stays at the border.
        let r = report(&sample(&[]), (50.0, -5.0), AREA);
        assert_eq!(u16::from_le_bytes([r[2], r[3]]), u16::MAX);
        assert_eq!(u16::from_le_bytes([r[4], r[5]]), 0);
    }

    #[test]
    fn a_turned_pen_erases_instead_of_drawing() {
        let at = (-960.0, 540.0);
        let hover = report(&sample(&[PenButtons::ERASER]), at, AREA);
        assert_eq!(hover[1], INVERT | IN_RANGE);
        let touch = report(&sample(&[PenButtons::ERASER, PenButtons::TIP]), at, AREA);
        assert_eq!(touch[1], INVERT | ERASER | IN_RANGE);
        assert_eq!(report(&PenSample::default(), at, AREA)[1], 0);
    }
}
