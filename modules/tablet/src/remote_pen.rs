//! Virtual pen that draws what the tablet of another PC does.

use std::io;

use evdev::uinput::VirtualDevice;
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, BusType, EventType, InputEvent, InputId,
    KeyCode as EvKey, PropType, UinputAbsSetup,
};

use crate::mapping::Desktop;
use crate::wire::{PenButtons, PenSample};

/// Finer than any display: about 270 units per pixel over 3840.
const POSITION_MAX: i32 = (1 << 20) - 1;
const PRESSURE_MAX: i32 = u16::MAX as i32;
/// Tilt is reported in hundredths of a degree; the kernel unit is one radian.
const TILT_PER_RADIAN: i32 = 5730;
const TILT_MAX: i32 = 9000;

const BUTTONS: [(PenButtons, EvKey); 3] = [
    (PenButtons::TIP, EvKey::BTN_TOUCH),
    (PenButtons::BARREL_1, EvKey::BTN_STYLUS),
    (PenButtons::BARREL_2, EvKey::BTN_STYLUS2),
];

/// Turns samples into input events. Kept apart from the device for testing.
#[derive(Debug, Default)]
struct Translator {
    /// PC the current pen belongs to.
    source: Option<String>,
    last: PenSample,
}

fn tool_of(sample: &PenSample) -> Option<EvKey> {
    if !sample.buttons.contains(PenButtons::IN_RANGE) {
        None
    } else if sample.buttons.contains(PenButtons::ERASER) {
        Some(EvKey::BTN_TOOL_RUBBER)
    } else {
        Some(EvKey::BTN_TOOL_PEN)
    }
}

impl Translator {
    /// Events of one sample, or `None` for a display this PC does not have.
    fn frame(
        &mut self,
        from: &str,
        desktop: &Desktop,
        display: &str,
        sample: PenSample,
    ) -> Option<Vec<InputEvent>> {
        let (x, y) = desktop.locate(display, sample.x_share(), sample.y_share())?;
        let mut frame = Vec::with_capacity(10);
        if tool_of(&self.last) != tool_of(&sample) && tool_of(&self.last).is_some() {
            // Changing the tool means lifting the old one first.
            frame.extend(self.lift_events());
        }
        self.source = Some(from.to_string());
        let axis =
            |code: AbsoluteAxisCode, v: i32| InputEvent::new(EventType::ABSOLUTE.0, code.0, v);
        let units = |v: f64| (v * f64::from(POSITION_MAX)).round() as i32;
        if let Some(tool) = tool_of(&sample) {
            frame.push(InputEvent::new(EventType::KEY.0, tool.code(), 1));
            frame.extend([
                axis(AbsoluteAxisCode::ABS_X, units(x)),
                axis(AbsoluteAxisCode::ABS_Y, units(y)),
                axis(AbsoluteAxisCode::ABS_PRESSURE, sample.pressure.into()),
                axis(AbsoluteAxisCode::ABS_TILT_X, sample.tilt_x.into()),
                axis(AbsoluteAxisCode::ABS_TILT_Y, sample.tilt_y.into()),
            ]);
            for (button, key) in BUTTONS {
                let on = i32::from(sample.buttons.contains(button));
                frame.push(InputEvent::new(EventType::KEY.0, key.code(), on));
            }
        }
        self.last = sample;
        Some(frame)
    }

    fn lift_events(&mut self) -> Vec<InputEvent> {
        let mut events = vec![InputEvent::new(
            EventType::ABSOLUTE.0,
            AbsoluteAxisCode::ABS_PRESSURE.0,
            0,
        )];
        for key in BUTTONS.map(|(_, key)| key) {
            events.push(InputEvent::new(EventType::KEY.0, key.code(), 0));
        }
        for tool in [EvKey::BTN_TOOL_PEN, EvKey::BTN_TOOL_RUBBER] {
            events.push(InputEvent::new(EventType::KEY.0, tool.code(), 0));
        }
        self.last = PenSample::default();
        events
    }
}

/// The virtual pen, created when the first sample arrives.
#[derive(Default)]
pub struct RemotePen {
    device: Option<VirtualDevice>,
    translator: Translator,
}

impl RemotePen {
    pub fn draw(&mut self, from: &str, desktop: &Desktop, display: &str, samples: &[PenSample]) {
        for &sample in samples {
            let Some(frame) = self.translator.frame(from, desktop, display, sample) else {
                return;
            };
            self.emit(&frame);
        }
    }

    /// Lifts the pen if it belongs to `from`, or in any case for `None`.
    pub fn lift(&mut self, from: Option<&str>) {
        if from.is_none() || self.translator.source.as_deref() == from {
            let events = self.translator.lift_events();
            if self.device.is_some() {
                self.emit(&events);
            }
        }
    }

    fn emit(&mut self, frame: &[InputEvent]) {
        if frame.is_empty() {
            return;
        }
        if self.device.is_none() {
            match build() {
                Ok(device) => self.device = Some(device),
                Err(err) => {
                    eprintln!("omniput-tablet: failed to create the remote pen: {err}");
                    return;
                }
            }
        }
        if let Some(device) = &mut self.device
            && let Err(err) = device.emit(frame)
        {
            eprintln!("omniput-tablet: remote pen emit failed: {err}");
        }
    }
}

fn build() -> io::Result<VirtualDevice> {
    let mut keys = AttributeSet::<EvKey>::new();
    for key in [EvKey::BTN_TOOL_PEN, EvKey::BTN_TOOL_RUBBER] {
        keys.insert(key);
    }
    for (_, key) in BUTTONS {
        keys.insert(key);
    }
    let mut props = AttributeSet::<PropType>::new();
    props.insert(PropType::POINTER);
    let mut builder = VirtualDevice::builder()?
        // The prefix keeps this module from grabbing its own device.
        .name("omniput-tablet remote pen")
        .input_id(InputId::new(BusType::BUS_VIRTUAL, 0, 0, 1))
        .with_keys(&keys)?
        .with_properties(&props)?;
    // libinput wants a size; a third of a metre is an ordinary tablet.
    let per_mm = POSITION_MAX / 330;
    for (code, min, max, resolution) in [
        (AbsoluteAxisCode::ABS_X, 0, POSITION_MAX, per_mm),
        (AbsoluteAxisCode::ABS_Y, 0, POSITION_MAX, per_mm),
        (AbsoluteAxisCode::ABS_PRESSURE, 0, PRESSURE_MAX, 0),
        (
            AbsoluteAxisCode::ABS_TILT_X,
            -TILT_MAX,
            TILT_MAX,
            TILT_PER_RADIAN,
        ),
        (
            AbsoluteAxisCode::ABS_TILT_Y,
            -TILT_MAX,
            TILT_MAX,
            TILT_PER_RADIAN,
        ),
    ] {
        let info = AbsInfo::new(0, min, max, 0, 0, resolution);
        builder = builder.with_absolute_axis(&UinputAbsSetup::new(code, info))?;
    }
    builder.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapping::{Display, Rect};

    fn desktop() -> Desktop {
        let mut desktop = Desktop::default();
        let display = |name: &str, x| Display {
            name: name.into(),
            rect: Rect {
                x,
                y: 0.0,
                w: 1000.0,
                h: 500.0,
            },
        };
        desktop.set_displays(vec![display("A", 0.0), display("B", 1000.0)]);
        desktop
    }

    fn value(frame: &[InputEvent], kind: EventType, code: u16) -> Option<i32> {
        frame
            .iter()
            .rev()
            .find(|e| e.event_type() == kind && e.code() == code)
            .map(InputEvent::value)
    }

    #[test]
    fn a_stroke_lands_on_its_display_and_is_lifted_at_the_end() {
        let mut t = Translator::default();
        let desktop = desktop();
        let down = PenSample {
            x: u32::MAX / 2,
            y: u32::MAX,
            pressure: 1234,
            buttons: PenButtons::IN_RANGE.with(PenButtons::TIP, true),
            ..PenSample::default()
        };
        let frame = t.frame("win", &desktop, "B", down).unwrap();
        let x = value(&frame, EventType::ABSOLUTE, AbsoluteAxisCode::ABS_X.0).unwrap();
        assert!((f64::from(x) / f64::from(POSITION_MAX) - 0.75).abs() < 1e-5);
        assert_eq!(
            value(&frame, EventType::KEY, EvKey::BTN_TOUCH.code()),
            Some(1)
        );
        assert_eq!(
            value(&frame, EventType::KEY, EvKey::BTN_TOOL_PEN.code()),
            Some(1)
        );

        let frame = t.frame("win", &desktop, "B", PenSample::default()).unwrap();
        for key in [EvKey::BTN_TOUCH, EvKey::BTN_TOOL_PEN] {
            assert_eq!(value(&frame, EventType::KEY, key.code()), Some(0));
        }
        assert!(t.frame("win", &desktop, "C", down).is_none());
    }

    #[test]
    fn turning_the_pen_over_lifts_it_first() {
        let mut t = Translator::default();
        let desktop = desktop();
        let pen = PenSample {
            buttons: PenButtons::IN_RANGE.with(PenButtons::TIP, true),
            ..PenSample::default()
        };
        let eraser = PenSample {
            buttons: PenButtons::IN_RANGE.with(PenButtons::ERASER, true),
            ..PenSample::default()
        };
        t.frame("win", &desktop, "A", pen).unwrap();
        let frame = t.frame("win", &desktop, "A", eraser).unwrap();
        let tools: Vec<_> = frame
            .iter()
            .filter(|e| {
                e.code() == EvKey::BTN_TOOL_PEN.code() || e.code() == EvKey::BTN_TOOL_RUBBER.code()
            })
            .map(|e| (e.code() == EvKey::BTN_TOOL_RUBBER.code(), e.value()))
            .collect();
        assert_eq!(tools, [(false, 0), (true, 0), (true, 1)]);
    }
}
