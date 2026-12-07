//! Pure 2D screen-layout geometry: graph-to-canvas placement, monitor
//! thumbnail normalization, and drag-and-drop adjacency inference.

use std::collections::{HashMap, VecDeque};

use omniput_proto::ipc_wire::ipc::{LayoutAxis, LayoutRelation};

pub const CANVAS_WIDTH: f32 = 640.0;
pub const CANVAS_HEIGHT: f32 = 300.0;
pub const NODE_WIDTH: f32 = 152.0;
pub const NODE_HEIGHT: f32 = 96.0;
const NODE_GAP_X: f32 = 28.0;
const NODE_GAP_Y: f32 = 24.0;
const MAX_SNAP_DISTANCE: f32 = 240.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputRect {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutEdge {
    pub first: String,
    pub axis: LayoutAxis,
    pub second: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedOutputRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub primary: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PositionedNode {
    pub name: String,
    pub fingerprint: String,
    pub is_local: bool,
    pub connected: bool,
    pub x: f32,
    pub y: f32,
    pub resolution_label: String,
    pub outputs: Vec<NormalizedOutputRect>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodeInput {
    pub name: String,
    pub fingerprint: String,
    pub is_local: bool,
    pub connected: bool,
    pub outputs: Vec<OutputRect>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferredRelation {
    pub subject: String,
    pub relation: LayoutRelation,
    pub anchor: String,
}

impl InferredRelation {
    pub fn description(&self) -> String {
        let rel = match self.relation {
            LayoutRelation::LeftOf => "left of",
            LayoutRelation::RightOf => "right of",
            LayoutRelation::Above => "above",
            LayoutRelation::Below => "below",
            LayoutRelation::Unspecified => "near",
        };
        format!("Place '{}' {} '{}'", self.subject, rel, self.anchor)
    }
}

pub fn normalize_outputs(
    outputs: &[OutputRect],
    box_w: f32,
    box_h: f32,
) -> (Vec<NormalizedOutputRect>, String) {
    if outputs.is_empty() {
        return (
            vec![NormalizedOutputRect {
                x: (box_w - 44.0) / 2.0,
                y: (box_h - 26.0) / 2.0,
                width: 44.0,
                height: 26.0,
                primary: true,
            }],
            "No outputs reported".to_string(),
        );
    }

    let min_x = outputs.iter().map(|o| o.x).min().unwrap_or(0);
    let min_y = outputs.iter().map(|o| o.y).min().unwrap_or(0);
    let max_x = outputs
        .iter()
        .map(|o| o.x.saturating_add(o.width.max(1)))
        .max()
        .unwrap_or(1920);
    let max_y = outputs
        .iter()
        .map(|o| o.y.saturating_add(o.height.max(1)))
        .max()
        .unwrap_or(1080);

    let span_w = (max_x - min_x).max(1) as f32;
    let span_h = (max_y - min_y).max(1) as f32;
    let pad = 4.0;
    let avail_w = (box_w - pad * 2.0).max(8.0);
    let avail_h = (box_h - pad * 2.0).max(8.0);
    let scale = (avail_w / span_w).min(avail_h / span_h);

    let drawn_w = span_w * scale;
    let drawn_h = span_h * scale;
    let offset_x = (box_w - drawn_w) / 2.0;
    let offset_y = (box_h - drawn_h) / 2.0;

    let rects = outputs
        .iter()
        .map(|o| NormalizedOutputRect {
            x: offset_x + (o.x - min_x) as f32 * scale,
            y: offset_y + (o.y - min_y) as f32 * scale,
            width: (o.width.max(1) as f32 * scale).max(6.0),
            height: (o.height.max(1) as f32 * scale).max(4.0),
            primary: o.primary,
        })
        .collect();

    let label = if outputs.len() == 1 {
        format!("{}×{}", outputs[0].width, outputs[0].height)
    } else {
        format!("{} displays", outputs.len())
    };

    (rects, label)
}

pub fn compute_layout_positions(
    nodes: &[NodeInput],
    edges: &[LayoutEdge],
    canvas_w: f32,
    canvas_h: f32,
) -> Vec<PositionedNode> {
    if nodes.is_empty() {
        return Vec::new();
    }

    let step_x = NODE_WIDTH + NODE_GAP_X;
    let step_y = NODE_HEIGHT + NODE_GAP_Y;

    let mut grid_pos: HashMap<String, (i32, i32)> = HashMap::new();
    let root_name = nodes
        .iter()
        .find(|n| n.is_local)
        .unwrap_or(&nodes[0])
        .name
        .clone();
    grid_pos.insert(root_name.clone(), (0, 0));

    let mut queue = VecDeque::new();
    queue.push_back(root_name);

    while let Some(cur) = queue.pop_front() {
        let Some(&(cx, cy)) = grid_pos.get(&cur) else {
            continue;
        };
        for edge in edges {
            if edge.first == cur && !grid_pos.contains_key(&edge.second) {
                let next = match edge.axis {
                    LayoutAxis::Horizontal => (cx + 1, cy),
                    LayoutAxis::Vertical => (cx, cy + 1),
                    LayoutAxis::Unspecified => continue,
                };
                grid_pos.insert(edge.second.clone(), next);
                queue.push_back(edge.second.clone());
            } else if edge.second == cur && !grid_pos.contains_key(&edge.first) {
                let next = match edge.axis {
                    LayoutAxis::Horizontal => (cx - 1, cy),
                    LayoutAxis::Vertical => (cx, cy - 1),
                    LayoutAxis::Unspecified => continue,
                };
                grid_pos.insert(edge.first.clone(), next);
                queue.push_back(edge.first.clone());
            }
        }
    }

    // Place any unlinked nodes in a bottom/side row so they don't overlap.
    let mut unlinked_col = 0i32;
    let max_y = grid_pos.values().map(|&(_, y)| y).max().unwrap_or(0);
    for node in nodes {
        if !grid_pos.contains_key(&node.name) {
            grid_pos.insert(node.name.clone(), (unlinked_col, max_y + 1));
            unlinked_col += 1;
        }
    }

    let min_gx = grid_pos.values().map(|&(x, _)| x).min().unwrap_or(0);
    let max_gx = grid_pos.values().map(|&(x, _)| x).max().unwrap_or(0);
    let min_gy = grid_pos.values().map(|&(_, y)| y).min().unwrap_or(0);
    let max_gy = grid_pos.values().map(|&(_, y)| y).max().unwrap_or(0);

    let total_w = (max_gx - min_gx) as f32 * step_x + NODE_WIDTH;
    let total_h = (max_gy - min_gy) as f32 * step_y + NODE_HEIGHT;
    let origin_x = ((canvas_w - total_w) / 2.0).max(16.0);
    let origin_y = ((canvas_h - total_h) / 2.0).max(16.0);

    nodes
        .iter()
        .map(|node| {
            let (gx, gy) = grid_pos.get(&node.name).copied().unwrap_or((0, 0));
            let x = origin_x + (gx - min_gx) as f32 * step_x;
            let y = origin_y + (gy - min_gy) as f32 * step_y;
            let (outputs, resolution_label) = normalize_outputs(&node.outputs, 128.0, 38.0);
            PositionedNode {
                name: node.name.clone(),
                fingerprint: node.fingerprint.clone(),
                is_local: node.is_local,
                connected: node.connected,
                x,
                y,
                resolution_label,
                outputs,
            }
        })
        .collect()
}

pub fn infer_drop_relation(
    nodes: &[PositionedNode],
    dragged_index: usize,
    drop_x: f32,
    drop_y: f32,
) -> Option<InferredRelation> {
    let dragged = nodes.get(dragged_index)?;
    let dragged_cx = drop_x + NODE_WIDTH / 2.0;
    let dragged_cy = drop_y + NODE_HEIGHT / 2.0;

    let mut best: Option<(f32, &PositionedNode, LayoutRelation)> = None;
    for (idx, other) in nodes.iter().enumerate() {
        if idx == dragged_index {
            continue;
        }
        let other_cx = other.x + NODE_WIDTH / 2.0;
        let other_cy = other.y + NODE_HEIGHT / 2.0;
        let dx = dragged_cx - other_cx;
        let dy = dragged_cy - other_cy;
        let dist = (dx * dx + dy * dy).sqrt();
        if dist > MAX_SNAP_DISTANCE {
            continue;
        }
        let relation = if dx.abs() >= dy.abs() {
            if dx >= 0.0 {
                LayoutRelation::RightOf
            } else {
                LayoutRelation::LeftOf
            }
        } else if dy >= 0.0 {
            LayoutRelation::Below
        } else {
            LayoutRelation::Above
        };

        if best.is_none_or(|(best_dist, _, _)| dist < best_dist) {
            best = Some((dist, other, relation));
        }
    }

    best.map(|(_, anchor, relation)| InferredRelation {
        subject: dragged.name.clone(),
        relation,
        anchor: anchor.name.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_layout_positions_places_horizontal_and_vertical_neighbors() {
        let nodes = vec![
            NodeInput {
                name: "hypr".into(),
                fingerprint: "aaaa".into(),
                is_local: true,
                connected: true,
                outputs: vec![OutputRect {
                    name: "DP-1".into(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    primary: true,
                }],
            },
            NodeInput {
                name: "win".into(),
                fingerprint: "bbbb".into(),
                is_local: false,
                connected: true,
                outputs: vec![],
            },
            NodeInput {
                name: "laptop".into(),
                fingerprint: "cccc".into(),
                is_local: false,
                connected: false,
                outputs: vec![],
            },
        ];
        let edges = vec![
            LayoutEdge {
                first: "hypr".into(),
                axis: LayoutAxis::Horizontal,
                second: "win".into(),
            },
            LayoutEdge {
                first: "hypr".into(),
                axis: LayoutAxis::Vertical,
                second: "laptop".into(),
            },
        ];

        let pos = compute_layout_positions(&nodes, &edges, CANVAS_WIDTH, CANVAS_HEIGHT);
        assert_eq!(pos.len(), 3);
        let hypr = &pos[0];
        let win = &pos[1];
        let laptop = &pos[2];

        assert!(win.x > hypr.x);
        assert!((win.y - hypr.y).abs() < 0.01);
        assert!((laptop.x - hypr.x).abs() < 0.01);
        assert!(laptop.y > hypr.y);
        assert_eq!(hypr.resolution_label, "1920×1080");
    }

    #[test]
    fn infer_drop_relation_picks_nearest_node_and_dominant_axis() {
        let nodes = vec![
            PositionedNode {
                name: "hypr".into(),
                fingerprint: "aaaa".into(),
                is_local: true,
                connected: true,
                x: 200.0,
                y: 100.0,
                resolution_label: "1920×1080".into(),
                outputs: vec![],
            },
            PositionedNode {
                name: "win".into(),
                fingerprint: "bbbb".into(),
                is_local: false,
                connected: true,
                x: 400.0,
                y: 100.0,
                resolution_label: "1920×1080".into(),
                outputs: vec![],
            },
        ];

        let right = infer_drop_relation(&nodes, 1, 370.0, 105.0).unwrap();
        assert_eq!(right.subject, "win");
        assert_eq!(right.relation, LayoutRelation::RightOf);
        assert_eq!(right.anchor, "hypr");

        let left = infer_drop_relation(&nodes, 1, 30.0, 100.0).unwrap();
        assert_eq!(left.relation, LayoutRelation::LeftOf);
        assert_eq!(left.anchor, "hypr");

        let above = infer_drop_relation(&nodes, 1, 200.0, 0.0).unwrap();
        assert_eq!(above.relation, LayoutRelation::Above);
        assert_eq!(above.anchor, "hypr");

        // Too far away -> None
        assert!(infer_drop_relation(&nodes, 1, 600.0, 400.0).is_none());
    }
}
