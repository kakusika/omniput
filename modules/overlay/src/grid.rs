//! Pure OS-independent layout engine for `grid` and `sectioned_grid` overlays,
//! plus rectangular cursor clamping and pinned anchor placement.

use crate::config::{OverlayAction, OverlayStyle, PinnedAnchor};

/// Outer padding around grid content in logical pixels.
pub const OUTER_PADDING: f32 = 12.0;
/// Top drag-handle grip height reserved on persistent pinned HUDs.
pub const PINNED_GRIP_HEIGHT: f32 = 18.0;
/// Gap between the pinned drag-handle grip and the first content row.
pub const PINNED_GRIP_GAP: f32 = 4.0;
/// Individual tile width in logical pixels (sized for origiri `ActionButton`).
pub const TILE_WIDTH: f32 = 136.0;
/// Individual tile height in logical pixels (sized for origiri `ActionButton`).
pub const TILE_HEIGHT: f32 = 38.0;
/// Horizontal gap between tiles in logical pixels.
pub const TILE_GAP_X: f32 = 8.0;
/// Vertical gap between tiles in logical pixels.
pub const TILE_GAP_Y: f32 = 8.0;
/// Height of a section header label in logical pixels.
pub const SECTION_HEADER_HEIGHT: f32 = 18.0;
/// Gap between a section header and its first tile row.
pub const SECTION_HEADER_GAP: f32 = 6.0;
/// Space above a horizontal section separator.
pub const SEPARATOR_TOP_GAP: f32 = 10.0;
/// Height of a horizontal section separator line.
pub const SEPARATOR_HEIGHT: f32 = 1.0;
/// Space below a horizontal section separator.
pub const SEPARATOR_BOTTOM_GAP: f32 = 10.0;

/// Single selectable item belonging to an overlay section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayItem {
    pub label: String,
    pub subtitle: String,
    pub active: bool,
    pub action: OverlayAction,
}

/// Logical grouping of overlay items (e.g. `"PCs"`, `"Controls"`, `"Shortcuts"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlaySection {
    pub title: String,
    pub items: Vec<OverlayItem>,
}

/// Positioned section header for `sectioned_grid` rendering.
#[derive(Debug, Clone, PartialEq)]
pub struct GridHeaderBox {
    pub title: String,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Positioned 1px horizontal separator line between consecutive sections.
#[derive(Debug, Clone, PartialEq)]
pub struct GridSeparatorBox {
    pub x: f32,
    pub y: f32,
    pub width: f32,
}

/// Positioned interactive tile in a `grid` or `sectioned_grid` layout.
#[derive(Debug, Clone, PartialEq)]
pub struct GridTileBox {
    pub index: usize,
    pub label: String,
    pub subtitle: String,
    pub active: bool,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub action: OverlayAction,
}

/// Computed pixel-exact layout for a `grid` or `sectioned_grid` overlay.
#[derive(Debug, Clone, PartialEq)]
pub struct GridLayout {
    pub width: f32,
    pub height: f32,
    pub headers: Vec<GridHeaderBox>,
    pub separators: Vec<GridSeparatorBox>,
    pub tiles: Vec<GridTileBox>,
}

impl GridLayout {
    /// Returns the required surface dimensions in logical pixels `(width, height)`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn size_u32(&self) -> (u32, u32) {
        (
            self.width.ceil().max(1.0) as u32,
            self.height.ceil().max(1.0) as u32,
        )
    }

    /// Returns the action for the tile at `index`, if any.
    pub fn action_at(&self, index: usize) -> Option<OverlayAction> {
        self.tiles.get(index).map(|t| t.action.clone())
    }
}

/// Computes exact `(width, height)` and element positions for either
/// [`OverlayStyle::Grid`] (flat tile grid) or [`OverlayStyle::SectionedGrid`]
/// (section headers + horizontal separators + tile grids).
pub fn compute_grid_layout(
    sections: &[OverlaySection],
    style: OverlayStyle,
    columns: u32,
) -> GridLayout {
    compute_grid_layout_with_top_padding(sections, style, columns, OUTER_PADDING)
}

/// Computes a pinned HUD layout with top space reserved for the drag grip bar.
pub fn compute_pinned_grid_layout(
    sections: &[OverlaySection],
    style: OverlayStyle,
    columns: u32,
) -> GridLayout {
    compute_grid_layout_with_top_padding(
        sections,
        style,
        columns,
        PINNED_GRIP_HEIGHT + PINNED_GRIP_GAP,
    )
}

fn compute_grid_layout_with_top_padding(
    sections: &[OverlaySection],
    style: OverlayStyle,
    columns: u32,
    top_padding: f32,
) -> GridLayout {
    let cols = columns.clamp(1, 6) as usize;
    let non_empty: Vec<&OverlaySection> =
        sections.iter().filter(|s| !s.items.is_empty()).collect();

    if non_empty.is_empty() {
        let min_w = OUTER_PADDING * 2.0 + TILE_WIDTH;
        let min_h = top_padding + OUTER_PADDING + TILE_HEIGHT;
        return GridLayout {
            width: min_w,
            height: min_h,
            headers: Vec::new(),
            separators: Vec::new(),
            tiles: Vec::new(),
        };
    }

    let max_items_in_row = match style {
        OverlayStyle::Grid => non_empty.iter().map(|s| s.items.len()).sum::<usize>(),
        OverlayStyle::SectionedGrid | OverlayStyle::Radial => non_empty
            .iter()
            .map(|s| s.items.len())
            .max()
            .unwrap_or(1),
    };
    let effective_cols = cols.min(max_items_in_row.max(1));
    let content_width =
        (effective_cols as f32) * TILE_WIDTH + ((effective_cols - 1) as f32) * TILE_GAP_X;
    let total_width = OUTER_PADDING * 2.0 + content_width;

    let mut headers = Vec::new();
    let mut separators = Vec::new();
    let mut tiles = Vec::new();
    let mut cursor_y = top_padding;

    match style {
        OverlayStyle::Grid => {
            let mut tile_index = 0usize;
            for sec in &non_empty {
                for item in &sec.items {
                    let col = tile_index % effective_cols;
                    let row = tile_index / effective_cols;
                    let x = OUTER_PADDING + (col as f32) * (TILE_WIDTH + TILE_GAP_X);
                    let y = cursor_y + (row as f32) * (TILE_HEIGHT + TILE_GAP_Y);
                    tiles.push(GridTileBox {
                        index: tile_index,
                        label: item.label.clone(),
                        subtitle: item.subtitle.clone(),
                        active: item.active,
                        x,
                        y,
                        width: TILE_WIDTH,
                        height: TILE_HEIGHT,
                        action: item.action.clone(),
                    });
                    tile_index += 1;
                }
            }
            let total_rows = tile_index.div_ceil(effective_cols);
            cursor_y +=
                (total_rows as f32) * TILE_HEIGHT + ((total_rows.saturating_sub(1)) as f32) * TILE_GAP_Y;
        }
        OverlayStyle::SectionedGrid | OverlayStyle::Radial => {
            let mut tile_index = 0usize;
            for (sec_idx, sec) in non_empty.iter().enumerate() {
                if sec_idx > 0 {
                    cursor_y += SEPARATOR_TOP_GAP;
                    separators.push(GridSeparatorBox {
                        x: OUTER_PADDING,
                        y: cursor_y,
                        width: content_width,
                    });
                    cursor_y += SEPARATOR_HEIGHT + SEPARATOR_BOTTOM_GAP;
                }

                if !sec.title.is_empty() {
                    headers.push(GridHeaderBox {
                        title: sec.title.clone(),
                        x: OUTER_PADDING,
                        y: cursor_y,
                        width: content_width,
                        height: SECTION_HEADER_HEIGHT,
                    });
                    cursor_y += SECTION_HEADER_HEIGHT + SECTION_HEADER_GAP;
                }

                for (local_idx, item) in sec.items.iter().enumerate() {
                    let col = local_idx % effective_cols;
                    let row = local_idx / effective_cols;
                    let x = OUTER_PADDING + (col as f32) * (TILE_WIDTH + TILE_GAP_X);
                    let y = cursor_y + (row as f32) * (TILE_HEIGHT + TILE_GAP_Y);
                    tiles.push(GridTileBox {
                        index: tile_index,
                        label: item.label.clone(),
                        subtitle: item.subtitle.clone(),
                        active: item.active,
                        x,
                        y,
                        width: TILE_WIDTH,
                        height: TILE_HEIGHT,
                        action: item.action.clone(),
                    });
                    tile_index += 1;
                }

                let rows = sec.items.len().div_ceil(effective_cols);
                cursor_y +=
                    (rows as f32) * TILE_HEIGHT + ((rows.saturating_sub(1)) as f32) * TILE_GAP_Y;
            }
        }
    }

    let total_height = cursor_y + OUTER_PADDING;

    GridLayout {
        width: total_width,
        height: total_height,
        headers,
        separators,
        tiles,
    }
}

/// Clamps a rectangular popup window of `(width, height)` centered around
/// `cursor` inside `work_area = (left, top, right, bottom)`.
pub fn clamp_rect_origin(
    cursor: (i32, i32),
    width: i32,
    height: i32,
    work_area: (i32, i32, i32, i32),
) -> (i32, i32) {
    let (left, top, right, bottom) = work_area;
    let max_x = (right - width).max(left);
    let max_y = (bottom - height).max(top);
    let origin_x = (cursor.0 - width / 2).clamp(left, max_x);
    let origin_y = (cursor.1 - height / 2).clamp(top, max_y);
    (origin_x, origin_y)
}

/// Clamps a top-left window origin `(x, y)` of `(width, height)` inside
/// `work_area = (left, top, right, bottom)`.
pub fn clamp_top_left_origin(
    origin: (i32, i32),
    width: i32,
    height: i32,
    work_area: (i32, i32, i32, i32),
) -> (i32, i32) {
    let (left, top, right, bottom) = work_area;
    let max_x = (right - width).max(left);
    let max_y = (bottom - height).max(top);
    (origin.0.clamp(left, max_x), origin.1.clamp(top, max_y))
}

/// Computes the `(x, y)` top-left origin for a persistent pinned overlay of
/// `(width, height)` anchored to `anchor` with `margin` inside
/// `work_area = (left, top, right, bottom)`.
pub fn compute_pinned_origin(
    work_area: (i32, i32, i32, i32),
    width: i32,
    height: i32,
    anchor: PinnedAnchor,
    margin: i32,
) -> (i32, i32) {
    let (left, top, right, bottom) = work_area;
    let m = margin.max(0);
    let max_x = (right - width).max(left);
    let max_y = (bottom - height).max(top);
    let center_x = left + (right - left - width) / 2;
    let center_y = top + (bottom - top - height) / 2;

    let raw_x = match anchor {
        PinnedAnchor::TopLeft | PinnedAnchor::BottomLeft | PinnedAnchor::Left => left + m,
        PinnedAnchor::TopRight | PinnedAnchor::BottomRight | PinnedAnchor::Right => {
            right - width - m
        }
        PinnedAnchor::Top | PinnedAnchor::Bottom => center_x,
    };

    let raw_y = match anchor {
        PinnedAnchor::TopLeft | PinnedAnchor::TopRight | PinnedAnchor::Top => top + m,
        PinnedAnchor::BottomLeft | PinnedAnchor::BottomRight | PinnedAnchor::Bottom => {
            bottom - height - m
        }
        PinnedAnchor::Left | PinnedAnchor::Right => center_y,
    };

    (raw_x.clamp(left, max_x), raw_y.clamp(top, max_y))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_sections() -> Vec<OverlaySection> {
        vec![
            OverlaySection {
                title: "PCs".to_string(),
                items: vec![
                    OverlayItem {
                        label: "Home".to_string(),
                        subtitle: "Local".to_string(),
                        active: true,
                        action: OverlayAction::ReturnHome,
                    },
                    OverlayItem {
                        label: "Windows".to_string(),
                        subtitle: "Online".to_string(),
                        active: false,
                        action: OverlayAction::GoToPeer("windows".to_string()),
                    },
                    OverlayItem {
                        label: "Mac".to_string(),
                        subtitle: "Offline".to_string(),
                        active: false,
                        action: OverlayAction::GoToPeer("mac".to_string()),
                    },
                ],
            },
            OverlaySection {
                title: "Controls".to_string(),
                items: vec![OverlayItem {
                    label: "Remap".to_string(),
                    subtitle: "Active".to_string(),
                    active: false,
                    action: OverlayAction::ToggleRemapPaused,
                }],
            },
        ]
    }

    #[test]
    fn flat_grid_layout_omits_headers_and_separators() {
        let sections = sample_sections();
        let layout = compute_grid_layout(&sections, OverlayStyle::Grid, 2);

        assert!(layout.headers.is_empty());
        assert!(layout.separators.is_empty());
        assert_eq!(layout.tiles.len(), 4);

        let expected_w = OUTER_PADDING * 2.0 + TILE_WIDTH * 2.0 + TILE_GAP_X;
        let expected_h = OUTER_PADDING * 2.0 + TILE_HEIGHT * 2.0 + TILE_GAP_Y;
        assert_eq!(layout.width, expected_w);
        assert_eq!(layout.height, expected_h);

        // Tile 0 at (0,0), Tile 1 at (1,0), Tile 2 at (0,1), Tile 3 at (1,1).
        assert_eq!(layout.tiles[0].x, OUTER_PADDING);
        assert_eq!(layout.tiles[0].y, OUTER_PADDING);
        assert_eq!(layout.tiles[1].x, OUTER_PADDING + TILE_WIDTH + TILE_GAP_X);
        assert_eq!(layout.tiles[1].y, OUTER_PADDING);
        assert_eq!(layout.tiles[2].x, OUTER_PADDING);
        assert_eq!(layout.tiles[2].y, OUTER_PADDING + TILE_HEIGHT + TILE_GAP_Y);
        assert_eq!(layout.tiles[3].x, OUTER_PADDING + TILE_WIDTH + TILE_GAP_X);
        assert_eq!(layout.tiles[3].y, OUTER_PADDING + TILE_HEIGHT + TILE_GAP_Y);
    }

    #[test]
    fn sectioned_grid_layout_places_headers_separators_and_tiles() {
        let sections = sample_sections();
        let layout = compute_grid_layout(&sections, OverlayStyle::SectionedGrid, 2);

        assert_eq!(layout.headers.len(), 2);
        assert_eq!(layout.headers[0].title, "PCs");
        assert_eq!(layout.headers[1].title, "Controls");
        assert_eq!(layout.separators.len(), 1);
        assert_eq!(layout.tiles.len(), 4);

        // First section: 3 items in 2 cols -> 2 rows.
        // Second section: 1 item in 2 cols -> 1 row.
        let sec0_h = SECTION_HEADER_HEIGHT + SECTION_HEADER_GAP + TILE_HEIGHT * 2.0 + TILE_GAP_Y;
        let sep_h = SEPARATOR_TOP_GAP + SEPARATOR_HEIGHT + SEPARATOR_BOTTOM_GAP;
        let sec1_h = SECTION_HEADER_HEIGHT + SECTION_HEADER_GAP + TILE_HEIGHT;
        let expected_h = OUTER_PADDING * 2.0 + sec0_h + sep_h + sec1_h;
        let expected_w = OUTER_PADDING * 2.0 + TILE_WIDTH * 2.0 + TILE_GAP_X;

        assert_eq!(layout.width, expected_w);
        assert_eq!(layout.height, expected_h);
        assert_eq!(
            layout.separators[0].y,
            OUTER_PADDING + sec0_h + SEPARATOR_TOP_GAP
        );
        assert_eq!(
            layout.headers[1].y,
            OUTER_PADDING + sec0_h + sep_h
        );
    }

    #[test]
    fn compute_pinned_origin_supports_all_eight_anchors() {
        let work_area = (0, 40, 1920, 1040);
        let w = 240;
        let h = 160;
        let m = 16;

        assert_eq!(
            compute_pinned_origin(work_area, w, h, PinnedAnchor::TopLeft, m),
            (16, 56)
        );
        assert_eq!(
            compute_pinned_origin(work_area, w, h, PinnedAnchor::TopRight, m),
            (1920 - 240 - 16, 56)
        );
        assert_eq!(
            compute_pinned_origin(work_area, w, h, PinnedAnchor::BottomLeft, m),
            (16, 1040 - 160 - 16)
        );
        assert_eq!(
            compute_pinned_origin(work_area, w, h, PinnedAnchor::BottomRight, m),
            (1920 - 240 - 16, 1040 - 160 - 16)
        );
        assert_eq!(
            compute_pinned_origin(work_area, w, h, PinnedAnchor::Top, m),
            ((1920 - 240) / 2, 56)
        );
        assert_eq!(
            compute_pinned_origin(work_area, w, h, PinnedAnchor::Bottom, m),
            ((1920 - 240) / 2, 1040 - 160 - 16)
        );
        assert_eq!(
            compute_pinned_origin(work_area, w, h, PinnedAnchor::Left, m),
            (16, 40 + (1000 - 160) / 2)
        );
        assert_eq!(
            compute_pinned_origin(work_area, w, h, PinnedAnchor::Right, m),
            (1920 - 240 - 16, 40 + (1000 - 160) / 2)
        );
    }

    #[test]
    fn clamp_rect_origin_keeps_popup_inside_work_area() {
        assert_eq!(
            clamp_rect_origin((10, 10), 240, 160, (0, 32, 1920, 1080)),
            (0, 32)
        );
        assert_eq!(
            clamp_rect_origin((1910, 1070), 240, 160, (0, 32, 1920, 1080)),
            (1680, 920)
        );
        assert_eq!(
            clamp_rect_origin((960, 540), 240, 160, (0, 32, 1920, 1080)),
            (840, 460)
        );
    }

    #[test]
    fn pinned_grid_layout_reserves_top_grip_bar_and_clamps_origin() {
        let sections = sample_sections();
        let popup = compute_grid_layout(&sections, OverlayStyle::SectionedGrid, 2);
        let pinned = compute_pinned_grid_layout(&sections, OverlayStyle::SectionedGrid, 2);

        let expected_shift = (PINNED_GRIP_HEIGHT + PINNED_GRIP_GAP) - OUTER_PADDING;
        assert_eq!(pinned.width, popup.width);
        assert_eq!(pinned.height, popup.height + expected_shift);
        assert_eq!(pinned.headers[0].y, PINNED_GRIP_HEIGHT + PINNED_GRIP_GAP);
        assert_eq!(pinned.tiles[0].y, popup.tiles[0].y + expected_shift);

        assert_eq!(
            clamp_top_left_origin((-50, -10), 240, 160, (0, 32, 1920, 1080)),
            (0, 32)
        );
        assert_eq!(
            clamp_top_left_origin((1800, 1000), 240, 160, (0, 32, 1920, 1080)),
            (1680, 920)
        );
        assert_eq!(
            clamp_top_left_origin((500, 300), 240, 160, (0, 32, 1920, 1080)),
            (500, 300)
        );
    }
}
