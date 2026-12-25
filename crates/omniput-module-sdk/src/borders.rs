//! Which parts of this PC's screen borders lead to which other PC.

use omniput_config::LayoutDirection;
use omniput_config::plane::{PlaneRect, SIDES};
use omniput_proto::ipc_wire::ipc::{LayoutDisplay, LayoutPc};

/// A part of one local display's border that touches a display of another PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedBorder {
    /// Name of the local display.
    pub display: String,
    pub side: LayoutDirection,
    /// Where it begins, counted from the display's top or left end.
    pub start: i32,
    pub length: i32,
    /// Fingerprint of the PC on the other side.
    pub peer: String,
}

fn rect(display: &LayoutDisplay) -> PlaneRect {
    PlaneRect {
        x: display.x,
        y: display.y,
        width: display.width,
        height: display.height,
    }
}

/// All borders this PC shares with others in `layout`, as reported by
/// [`crate::ModuleEvent::LayoutChanged`].
#[must_use]
pub fn shared_borders(layout: &[LayoutPc]) -> Vec<SharedBorder> {
    let mut borders = Vec::new();
    let local = layout.iter().filter(|pc| pc.is_local);
    for display in local.flat_map(|pc| &pc.displays) {
        let own = rect(display);
        for side in SIDES {
            let origin = match side {
                LayoutDirection::Left | LayoutDirection::Right => own.y,
                LayoutDirection::Up | LayoutDirection::Down => own.x,
            };
            for pc in layout.iter().filter(|pc| !pc.is_local) {
                for other in &pc.displays {
                    if let Some((start, end)) = own.contact(side, &rect(other)) {
                        borders.push(SharedBorder {
                            display: display.name.clone(),
                            side,
                            start: start - origin,
                            length: end - start,
                            peer: pc.fingerprint.clone(),
                        });
                    }
                }
            }
        }
    }
    borders
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pc(name: &str, is_local: bool, displays: &[(&str, i32, i32, i32, i32)]) -> LayoutPc {
        LayoutPc {
            name: name.into(),
            fingerprint: format!("fp-{name}"),
            is_local,
            displays: displays
                .iter()
                .map(|&(name, x, y, width, height)| LayoutDisplay {
                    name: name.into(),
                    x,
                    y,
                    width,
                    height,
                })
                .collect(),
        }
    }

    #[test]
    fn only_borders_to_other_pcs_are_shared_and_count_from_the_display() {
        let layout = [
            pc(
                "me",
                true,
                &[("A", 0, 0, 1920, 1080), ("B", 1920, 500, 1920, 1080)],
            ),
            pc("win", false, &[("D", 3840, 0, 1920, 1080)]),
        ];
        assert_eq!(
            shared_borders(&layout),
            [SharedBorder {
                display: "B".into(),
                side: LayoutDirection::Right,
                start: 0,
                length: 580,
                peer: "fp-win".into(),
            }]
        );
        assert!(shared_borders(&layout[..1]).is_empty());
    }
}
