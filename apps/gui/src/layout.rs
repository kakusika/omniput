//! Model of the layout page: PCs in the shared plane, drawn to scale and moved
//! by dragging or with the arrow keys.
//!
//! Where a PC ends up is computed by the same [`Plane::settle`] the core uses,
//! so what a drag shows is what dropping it does.

use omniput_config::LayoutDirection;
use omniput_config::plane::{PcDisplays, Plane, PlaneRect};

/// Share of the canvas the PCs may fill, leaving room to drag one around them.
const FILL: f32 = 0.7;
/// Largest scale, so that a single PC does not fill the canvas.
const MAX_SCALE: f32 = 0.12;
/// Distance in canvas pixels within which borders line up while dragging.
const SNAP: f32 = 8.0;
/// Thickness of the line marking a border the pointer can cross.
const GATE_THICKNESS: f32 = 4.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutDisplay {
    pub name: String,
    /// In plane coordinates.
    pub rect: PlaneRect,
}

/// A PC as the daemon placed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutPc {
    pub name: String,
    pub fingerprint: String,
    pub is_local: bool,
    pub connected: bool,
    pub displays: Vec<LayoutDisplay>,
}

/// A rectangle in canvas pixels.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CanvasRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// One display to draw.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayTile {
    /// Index of the PC, the same for all its displays.
    pub pc: usize,
    pub pc_name: String,
    pub is_local: bool,
    pub connected: bool,
    pub label: String,
    pub rect: CanvasRect,
}

/// A request to move a PC to a position in the plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Move {
    pub fingerprint: String,
    pub x: i32,
    pub y: i32,
}

/// Where the dragged PC would go.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Preview {
    pub displays: Vec<CanvasRect>,
    pub gates: Vec<CanvasRect>,
}

/// How plane coordinates map to the canvas.
#[derive(Debug, Clone, Copy, PartialEq)]
struct View {
    scale: f32,
    x: f32,
    y: f32,
}

impl View {
    fn rect(&self, r: PlaneRect) -> CanvasRect {
        CanvasRect {
            x: self.x + r.x as f32 * self.scale,
            y: self.y + r.y as f32 * self.scale,
            width: r.width as f32 * self.scale,
            height: r.height as f32 * self.scale,
        }
    }
}

#[derive(Debug, Default)]
pub struct LayoutEditor {
    pcs: Vec<LayoutPc>,
    canvas: (f32, f32),
    dragging: bool,
    /// What the daemon reported during a drag, shown once it ends.
    pending: Option<Vec<LayoutPc>>,
}

impl LayoutEditor {
    /// Takes over the layout reported by the daemon. During a drag the picture
    /// stays as it is, so nothing moves under the pointer.
    pub fn update(&mut self, pcs: Vec<LayoutPc>) {
        if self.dragging {
            self.pending = Some(pcs);
        } else {
            self.pcs = pcs;
        }
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn resize(&mut self, width: f32, height: f32) {
        self.canvas = (width, height);
    }

    pub fn tiles(&self) -> Vec<DisplayTile> {
        let view = self.view();
        self.pcs
            .iter()
            .enumerate()
            .flat_map(|(pc, p)| {
                p.displays.iter().map(move |d| DisplayTile {
                    pc,
                    pc_name: p.name.clone(),
                    is_local: p.is_local,
                    connected: p.connected,
                    label: format!("{}  {}×{}", d.name, d.rect.width, d.rect.height),
                    rect: view.rect(d.rect),
                })
            })
            .collect()
    }

    /// Lines along all borders the pointer can cross.
    pub fn gates(&self) -> Vec<CanvasRect> {
        self.gate_lines(&self.settled(None))
    }

    /// Shows where PC `pc` goes when dropped `(dx, dy)` canvas pixels from
    /// where it is.
    pub fn drag(&mut self, pc: usize, dx: f32, dy: f32) -> Preview {
        let Some(target) = self.drop_target(pc, dx, dy) else {
            return Preview::default();
        };
        self.dragging = true;
        let view = self.view();
        let plane = self.settled(Some((pc, target)));
        Preview {
            displays: plane
                .pc(&self.pcs[pc].fingerprint)
                .map(|p| p.displays.iter().map(|&d| view.rect(d)).collect())
                .unwrap_or_default(),
            gates: self.gate_lines(&plane),
        }
    }

    /// Ends a drag. The PC stays where it was dropped without waiting for the
    /// daemon to confirm.
    pub fn drop(&mut self, pc: usize, dx: f32, dy: f32) -> Option<Move> {
        let target = self.drop_target(pc, dx, dy);
        self.cancel_drag();
        self.apply(pc, target?)
    }

    pub fn cancel_drag(&mut self) {
        self.dragging = false;
        if let Some(pcs) = self.pending.take() {
            self.pcs = pcs;
        }
    }

    /// Moves a PC by `(dx, dy)` pixels of the plane.
    pub fn nudge(&mut self, pc: usize, dx: i32, dy: i32) -> Option<Move> {
        let bounds = self.bounds_of(pc)?;
        self.apply(pc, (bounds.x + dx, bounds.y + dy))
    }

    fn apply(&mut self, pc: usize, target: (i32, i32)) -> Option<Move> {
        let plane = self.settled(Some((pc, target)));
        let before = self.pcs.clone();
        for p in &mut self.pcs {
            if let Some(placed) = plane.pc(&p.fingerprint) {
                for (display, rect) in p.displays.iter_mut().zip(&placed.displays) {
                    display.rect = *rect;
                }
            }
        }
        let (x, y) = plane.pc(&self.pcs.get(pc)?.fingerprint)?.position();
        (self.pcs != before).then(|| Move {
            fingerprint: self.pcs[pc].fingerprint.clone(),
            x,
            y,
        })
    }

    /// Plane position for a drop, lined up with nearby borders of other PCs.
    fn drop_target(&self, pc: usize, dx: f32, dy: f32) -> Option<(i32, i32)> {
        let own = self.bounds_of(pc)?;
        let scale = self.view().scale;
        let x = own.x + (dx / scale).round() as i32;
        let y = own.y + (dy / scale).round() as i32;
        let reach = (SNAP / scale) as i32;
        let others = || {
            self.pcs
                .iter()
                .enumerate()
                .filter(move |(i, _)| *i != pc)
                .flat_map(|(_, p)| &p.displays)
                .map(|d| d.rect)
        };
        let snap = |value: i32, lines: Vec<i32>| {
            lines
                .into_iter()
                .filter(|line| (line - value).abs() <= reach)
                .min_by_key(|line| (line - value).abs())
                .unwrap_or(value)
        };
        let xs = others().flat_map(|o| {
            [
                o.x,
                o.x + o.width,
                o.x - own.width,
                o.x + o.width - own.width,
            ]
        });
        let ys = others().flat_map(|o| {
            [
                o.y,
                o.y + o.height,
                o.y - own.height,
                o.y + o.height - own.height,
            ]
        });
        Some((snap(x, xs.collect()), snap(y, ys.collect())))
    }

    /// The plane as the core will compute it, with one PC moved.
    fn settled(&self, moved: Option<(usize, (i32, i32))>) -> Plane {
        let entry = |pc: &LayoutPc, position: Option<(i32, i32)>| {
            let displays: Vec<PlaneRect> = pc.displays.iter().map(|d| d.rect).collect();
            PcDisplays {
                position: position.or_else(|| {
                    Some((
                        displays.iter().map(|d| d.x).min()?,
                        displays.iter().map(|d| d.y).min()?,
                    ))
                }),
                pc: pc.fingerprint.clone(),
                displays,
            }
        };
        let moved_idx = moved.map(|(i, _)| i);
        let mut pcs: Vec<PcDisplays> = self
            .pcs
            .iter()
            .enumerate()
            .filter(|(i, _)| Some(*i) != moved_idx)
            .map(|(_, pc)| entry(pc, None))
            .collect();
        // The PC being moved gives way to the others.
        if let Some((i, target)) = moved {
            pcs.push(entry(&self.pcs[i], Some(target)));
        }
        Plane::settle(&pcs)
    }

    fn gate_lines(&self, plane: &Plane) -> Vec<CanvasRect> {
        let view = self.view();
        let mut lines = Vec::new();
        for pc in plane.pcs() {
            for (side, rect) in plane.borders(&pc.pc) {
                // Each border belongs to two PCs; draw it once.
                if matches!(side, LayoutDirection::Right | LayoutDirection::Down) {
                    let mut line = view.rect(rect);
                    if side == LayoutDirection::Right {
                        line.x -= GATE_THICKNESS / 2.0;
                        line.width = GATE_THICKNESS;
                    } else {
                        line.y -= GATE_THICKNESS / 2.0;
                        line.height = GATE_THICKNESS;
                    }
                    lines.push(line);
                }
            }
        }
        lines
    }

    fn bounds_of(&self, pc: usize) -> Option<PlaneRect> {
        bounds(self.pcs.get(pc)?.displays.iter().map(|d| d.rect))
    }

    /// Fits all PCs into the canvas, centered.
    fn view(&self) -> View {
        let (width, height) = self.canvas;
        let all = bounds(self.pcs.iter().flat_map(|p| &p.displays).map(|d| d.rect));
        let Some(all) = all.filter(|_| width > 0.0 && height > 0.0) else {
            return View {
                scale: MAX_SCALE,
                x: 0.0,
                y: 0.0,
            };
        };
        let scale = (width * FILL / all.width as f32)
            .min(height * FILL / all.height as f32)
            .min(MAX_SCALE);
        View {
            scale,
            x: width / 2.0 - (all.x as f32 + all.width as f32 / 2.0) * scale,
            y: height / 2.0 - (all.y as f32 + all.height as f32 / 2.0) * scale,
        }
    }
}

fn bounds(rects: impl Iterator<Item = PlaneRect>) -> Option<PlaneRect> {
    rects.reduce(|a, b| {
        let (x, y) = (a.x.min(b.x), a.y.min(b.y));
        PlaneRect {
            x,
            y,
            width: (a.x + a.width).max(b.x + b.width) - x,
            height: (a.y + a.height).max(b.y + b.height) - y,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pc(name: &str, displays: &[(i32, i32, i32, i32)]) -> LayoutPc {
        LayoutPc {
            name: name.into(),
            fingerprint: format!("fp-{name}"),
            is_local: name == "hypr",
            connected: true,
            displays: displays
                .iter()
                .map(|&(x, y, width, height)| LayoutDisplay {
                    name: "DP-1".into(),
                    rect: PlaneRect {
                        x,
                        y,
                        width,
                        height,
                    },
                })
                .collect(),
        }
    }

    /// Two displays on the left, one PC on the right.
    fn editor() -> LayoutEditor {
        let mut editor = LayoutEditor::default();
        editor.resize(640.0, 360.0);
        editor.update(vec![
            pc("hypr", &[(0, 0, 1920, 1080), (1920, 0, 1920, 1080)]),
            pc("win", &[(3840, 0, 1920, 1080)]),
        ]);
        editor
    }

    #[test]
    fn displays_are_drawn_to_scale_inside_the_canvas() {
        let tiles = editor().tiles();
        assert_eq!(tiles.len(), 3);
        assert_eq!((tiles[0].pc, tiles[1].pc, tiles[2].pc), (0, 0, 1));
        for t in &tiles {
            assert!((t.rect.width / t.rect.height - 16.0 / 9.0).abs() < 0.01);
            assert!(t.rect.x >= 0.0 && t.rect.x + t.rect.width <= 640.0);
            assert!(t.rect.y >= 0.0 && t.rect.y + t.rect.height <= 360.0);
        }
        // Neighbors touch.
        let gap = tiles[2].rect.x - (tiles[1].rect.x + tiles[1].rect.width);
        assert!(gap.abs() < 0.01);
    }

    #[test]
    fn dropping_does_what_the_preview_showed() {
        let mut editor = editor();
        let scale = editor.view().scale;
        // Below the first display, a little off its left border.
        let (dx, dy) = ((-3840.0 + 30.0) * scale, 1000.0 * scale);
        let preview = editor.drag(1, dx, dy);
        assert_eq!(preview.gates.len(), 1);
        let shown = preview.displays[0];
        let request = editor.drop(1, dx, dy).unwrap();
        assert_eq!((request.x, request.y), (0, 1080));
        assert_eq!(request.fingerprint, "fp-win");
        // The view is fitted again after the drop, so compare sizes to scale.
        let rescale = editor.view().scale / scale;
        let tile = editor.tiles()[2].rect;
        assert!((tile.width - shown.width * rescale).abs() < 0.01);
    }

    #[test]
    fn a_report_during_a_drag_waits_for_its_end() {
        let mut editor = editor();
        editor.drag(1, 5.0, 0.0);
        editor.update(vec![pc("hypr", &[(0, 0, 1920, 1080)])]);
        assert_eq!(editor.tiles().len(), 3);
        editor.cancel_drag();
        assert_eq!(editor.tiles().len(), 1);
    }

    #[test]
    fn nudging_slides_along_the_border() {
        let mut editor = editor();
        let request = editor.nudge(1, 0, 10).unwrap();
        assert_eq!((request.x, request.y), (3840, 10));
        // Away from the only neighbor there is nowhere to go.
        assert_eq!(editor.nudge(1, 10, 0), None);
    }
}
