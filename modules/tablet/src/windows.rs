//! Windows backend of `omniput-tablet`.
//!
//! A tablet attached to this PC is left to the vendor's driver, which also maps
//! its buttons to shortcut keys. What this module does here is let the pens of
//! other PCs draw, through the virtual pen driver.

use std::sync::mpsc::Receiver;

use crate::ipc::{Notifier, TabletInput};
use crate::mapping::Desktop;
use crate::vpen::{self, Feed};
use crate::vpen_report::{PenArea, report};
use crate::wire::{Message, PenSample};

/// The virtual pen while a pen of another PC uses it.
struct ActivePen {
    from: String,
    feed: Feed,
    area: PenArea,
    /// Where it was last, to lift it there.
    at: (f64, f64),
}

impl ActivePen {
    fn write(&self, sample: &PenSample) {
        if let Err(err) = self.feed.write(&report(sample, self.at, self.area)) {
            eprintln!("omniput-tablet: virtual pen write failed: {err}");
        }
    }
}

impl Drop for ActivePen {
    fn drop(&mut self) {
        self.write(&PenSample::default());
    }
}

pub fn run(rx: Receiver<TabletInput>, notifier: Notifier) {
    vpen::use_real_pixels();
    let mut desktop = Desktop::default();
    let mut active: Option<ActivePen> = None;
    while let Ok(input) = rx.recv() {
        match input {
            TabletInput::Displays { pc_name, displays } => {
                desktop.pc_name = pc_name;
                desktop.set_displays(displays);
                if let Some(pen) = &mut active {
                    pen.area = vpen::mapped_area();
                }
            }
            TabletInput::Peer { pc, reachable } => {
                if !reachable && active.as_ref().is_some_and(|pen| pen.from == pc) {
                    active = None;
                }
            }
            TabletInput::Disconnected => active = None,
            TabletInput::Message { from, message } => {
                let Message::Pen { display, samples } = message else {
                    continue;
                };
                if active.as_ref().is_none_or(|pen| pen.from != from) {
                    // Lift the other pen before this one takes over.
                    drop(active.take());
                    active = Feed::open().map(|feed| ActivePen {
                        from: from.clone(),
                        feed,
                        area: vpen::mapped_area(),
                        at: (0.0, 0.0),
                    });
                }
                let Some(pen) = &mut active else {
                    notifier.send(&from, &Message::Refused);
                    continue;
                };
                for sample in &samples {
                    let Some(at) = desktop.pixel(&display, sample.x_share(), sample.y_share())
                    else {
                        break;
                    };
                    pen.at = at;
                    pen.write(sample);
                }
            }
            _ => {}
        }
    }
}
