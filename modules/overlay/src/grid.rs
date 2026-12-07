//! Pure OS-independent layout engine for `grid` and `sectioned_grid` overlays,
//! resizable HUD geometry, edge hit-testing, cursor clamping, and pinned anchor
//! placement.

use crate::config::{
    GridOverlayConfig, GridResizeMode, MAX_GRID_COLUMNS, MAX_GRID_TILE_HEIGHT, MAX_GRID_TILE_WIDTH,
    MIN_GRID_COLUMNS, MIN_GRID_TILE_HEIGHT, MIN_GRID_TILE_WIDTH, OverlayAction, OverlayStyle,
    PinnedAnchor, TileDisplayMode,
};

/// Outer padding around grid content in logical pixels.
pub const OUTER_PADDING: f32 = 12.0;
/// Top chrome bar height reserved on persistent pinned HUDs (holds drag handle
/// and lock/reset/hide controls when unlocked, or subtle lock toggle when locked
/// so toggling lock state never shifts tiles).
pub const PINNED_BAR_HEIGHT: f32 = 26.0;
/// Gap between the pinned top chrome bar and the first content row.
pub const PINNED_BAR_GAP: f32 = 4.0;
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

/// Tile width threshold below which [`TileDisplayMode::Auto`] switches to icon-only.
pub const COMPACT_TILE_WIDTH_THRESHOLD: f32 = 76.0;

/// Default hit-test thickness in logical pixels for cardinal resize edges.
pub const RESIZE_BORDER_THICKNESS: f32 = 6.0;
/// Default hit-test corner size in logical pixels for diagonal resize corners.
pub const RESIZE_CORNER_SIZE: f32 = 12.0;
/// Width of the top-left chrome button zone reserved for the Lock/Unlock toggle
/// on a pinned HUD in logical pixels (button sits at `x: 4..26`).
pub const PINNED_LEFT_CHROME_WIDTH: f32 = 28.0;
/// Width of the top-right chrome button strip reserved for Settings, Reset & Close
/// controls on an unlocked pinned HUD in logical pixels (`x: width-72..width-2`).
pub const PINNED_RIGHT_CHROME_WIDTH: f32 = 76.0;

const MIN_TILE_W: f32 = MIN_GRID_TILE_WIDTH as f32;
const MAX_TILE_W: f32 = MAX_GRID_TILE_WIDTH as f32;
const MIN_TILE_H: f32 = MIN_GRID_TILE_HEIGHT as f32;
const MAX_TILE_H: f32 = MAX_GRID_TILE_HEIGHT as f32;

/// Single selectable item belonging to an overlay section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayItem {
    pub label: String,
    pub subtitle: String,
    pub icon: Option<String>,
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
    pub icon: Option<String>,
    pub show_icon: bool,
    pub show_label: bool,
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
    /// Minimum valid panel width in logical pixels for the current style & resize mode.
    pub min_width: f32,
    /// Minimum valid panel height in logical pixels for the current column count.
    pub min_height: f32,
    /// Effective column count chosen for this layout.
    pub effective_columns: usize,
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

/// Input parameters for [`compute_grid_layout_for_request`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridLayoutRequest {
    pub style: OverlayStyle,
    pub columns: u32,
    pub grid: GridOverlayConfig,
    pub pinned: bool,
    /// Optional explicit target surface size `(width, height)` in logical pixels
    /// from user resizing. When `None`, the natural size is computed from
    /// `grid.tile_width`, `grid.tile_height`, and `columns`.
    pub target_size: Option<(f32, f32)>,
}

/// Computes exact `(width, height)` and element positions for a popup
/// [`OverlayStyle::Grid`] or [`OverlayStyle::SectionedGrid`] overlay using
/// default [`GridOverlayConfig`] settings.
#[cfg(test)]
pub fn compute_grid_layout(
    sections: &[OverlaySection],
    style: OverlayStyle,
    columns: u32,
) -> GridLayout {
    compute_grid_layout_for_request(
        sections,
        GridLayoutRequest {
            style,
            columns,
            grid: GridOverlayConfig::default(),
            pinned: false,
            target_size: None,
        },
    )
}

/// Computes a pinned HUD layout with top space reserved for the pinned chrome bar,
/// using default [`GridOverlayConfig`] settings.
#[cfg(test)]
pub fn compute_pinned_grid_layout(
    sections: &[OverlaySection],
    style: OverlayStyle,
    columns: u32,
) -> GridLayout {
    compute_grid_layout_for_request(
        sections,
        GridLayoutRequest {
            style,
            columns,
            grid: GridOverlayConfig::default(),
            pinned: true,
            target_size: None,
        },
    )
}

/// Resolves whether a tile should render its icon and/or label for a given
/// [`TileDisplayMode`] and computed `tile_width`.
fn resolve_tile_display(mode: TileDisplayMode, has_icon: bool, tile_width: f32) -> (bool, bool) {
    match mode {
        TileDisplayMode::Auto => {
            if has_icon && tile_width < COMPACT_TILE_WIDTH_THRESHOLD {
                (true, false)
            } else {
                (has_icon, true)
            }
        }
        TileDisplayMode::IconLabel => (has_icon, true),
        TileDisplayMode::IconOnly => {
            if has_icon {
                (true, false)
            } else {
                // Fallback so a tile without an icon is never completely blank.
                (false, true)
            }
        }
        TileDisplayMode::LabelOnly => (false, true),
    }
}

/// Computes fixed vertical chrome height (excluding tile row heights) and total
/// tile rows across `non_empty` sections for a given `style` and `effective_cols`.
fn vertical_metrics(
    non_empty: &[&OverlaySection],
    style: OverlayStyle,
    effective_cols: usize,
    top_padding: f32,
) -> (f32, usize) {
    match style {
        OverlayStyle::Grid => {
            let total_items: usize = non_empty.iter().map(|s| s.items.len()).sum();
            let total_rows = total_items.div_ceil(effective_cols).max(1);
            let fixed_h = top_padding
                + OUTER_PADDING
                + ((total_rows.saturating_sub(1)) as f32) * TILE_GAP_Y;
            (fixed_h, total_rows)
        }
        OverlayStyle::SectionedGrid | OverlayStyle::Radial | OverlayStyle::Pie => {
            let mut fixed_h = top_padding + OUTER_PADDING;
            let mut total_rows = 0usize;
            for (sec_idx, sec) in non_empty.iter().enumerate() {
                if sec_idx > 0 {
                    fixed_h += SEPARATOR_TOP_GAP + SEPARATOR_HEIGHT + SEPARATOR_BOTTOM_GAP;
                }
                if !sec.title.is_empty() {
                    fixed_h += SECTION_HEADER_HEIGHT + SECTION_HEADER_GAP;
                }
                let rows = sec.items.len().div_ceil(effective_cols).max(1);
                total_rows += rows;
                fixed_h += ((rows.saturating_sub(1)) as f32) * TILE_GAP_Y;
            }
            (fixed_h, total_rows.max(1))
        }
    }
}

/// Computes a pixel-exact [`GridLayout`] for `sections` and `req`, supporting
/// natural sizing, responsive reflow resizing, fixed-column scale resizing,
/// height scaling, and adaptive icon/label tile presentation.
pub fn compute_grid_layout_for_request(
    sections: &[OverlaySection],
    req: GridLayoutRequest,
) -> GridLayout {
    let top_padding = if req.pinned {
        PINNED_BAR_HEIGHT + PINNED_BAR_GAP
    } else {
        OUTER_PADDING
    };
    let configured_cols = req.columns.clamp(MIN_GRID_COLUMNS, MAX_GRID_COLUMNS) as usize;
    let base_tile_w = (req.grid.tile_width as f32).clamp(MIN_TILE_W, MAX_TILE_W);
    let base_tile_h = (req.grid.tile_height as f32).clamp(MIN_TILE_H, MAX_TILE_H);

    let non_empty: Vec<&OverlaySection> = sections.iter().filter(|s| !s.items.is_empty()).collect();

    if non_empty.is_empty() {
        let min_w = OUTER_PADDING * 2.0 + MIN_TILE_W;
        let min_h = top_padding + OUTER_PADDING + MIN_TILE_H;
        let natural_w = OUTER_PADDING * 2.0 + base_tile_w;
        let natural_h = top_padding + OUTER_PADDING + base_tile_h;
        let (width, height) = match req.target_size {
            Some((tw, th)) => (tw.max(min_w), th.max(min_h)),
            None => (natural_w, natural_h),
        };
        return GridLayout {
            width,
            height,
            min_width: min_w,
            min_height: min_h,
            effective_columns: 1,
            headers: Vec::new(),
            separators: Vec::new(),
            tiles: Vec::new(),
        };
    }

    let max_items_in_row = match req.style {
        OverlayStyle::Grid => non_empty.iter().map(|s| s.items.len()).sum::<usize>(),
        OverlayStyle::SectionedGrid | OverlayStyle::Radial | OverlayStyle::Pie => {
            non_empty.iter().map(|s| s.items.len()).max().unwrap_or(1)
        }
    }
    .max(1);

    let natural_cols = configured_cols.min(max_items_in_row).max(1);

    let min_width = match req.grid.resize_mode {
        GridResizeMode::Reflow => OUTER_PADDING * 2.0 + MIN_TILE_W,
        GridResizeMode::Scale => {
            OUTER_PADDING * 2.0
                + (natural_cols as f32) * MIN_TILE_W
                + ((natural_cols.saturating_sub(1)) as f32) * TILE_GAP_X
        }
    };

    let (effective_cols, tile_w, content_width, total_width) = match req.target_size {
        None => {
            let cw = (natural_cols as f32) * base_tile_w
                + ((natural_cols.saturating_sub(1)) as f32) * TILE_GAP_X;
            (natural_cols, base_tile_w, cw, OUTER_PADDING * 2.0 + cw)
        }
        Some((req_w, _)) => {
            let clamped_w = req_w.max(min_width);
            let avail_w = (clamped_w - OUTER_PADDING * 2.0).max(MIN_TILE_W);
            let cols = match req.grid.resize_mode {
                GridResizeMode::Reflow => {
                    let fitting = ((avail_w + TILE_GAP_X) / (base_tile_w + TILE_GAP_X))
                        .floor()
                        .max(1.0) as usize;
                    fitting.clamp(1, max_items_in_row)
                }
                GridResizeMode::Scale => natural_cols,
            };
            let gaps_w = ((cols.saturating_sub(1)) as f32) * TILE_GAP_X;
            let tw = ((avail_w - gaps_w) / (cols as f32)).max(MIN_TILE_W);
            let cw = (cols as f32) * tw + gaps_w;
            (cols, tw, cw, OUTER_PADDING * 2.0 + cw)
        }
    };

    let (fixed_h, total_rows) = vertical_metrics(&non_empty, req.style, effective_cols, top_padding);
    let min_height = fixed_h + (total_rows as f32) * MIN_TILE_H;

    let tile_h = match req.target_size {
        None => base_tile_h,
        Some((_, req_h)) => {
            let avail_rows_h = (req_h - fixed_h).max((total_rows as f32) * MIN_TILE_H);
            (avail_rows_h / (total_rows as f32)).clamp(MIN_TILE_H, MAX_TILE_H)
        }
    };

    let mut headers = Vec::new();
    let mut separators = Vec::new();
    let mut tiles = Vec::new();
    let mut cursor_y = top_padding;

    match req.style {
        OverlayStyle::Grid => {
            let mut tile_index = 0usize;
            for sec in &non_empty {
                for item in &sec.items {
                    let col = tile_index % effective_cols;
                    let row = tile_index / effective_cols;
                    let x = OUTER_PADDING + (col as f32) * (tile_w + TILE_GAP_X);
                    let y = cursor_y + (row as f32) * (tile_h + TILE_GAP_Y);
                    let (show_icon, show_label) =
                        resolve_tile_display(req.grid.tile_display, item.icon.is_some(), tile_w);
                    tiles.push(GridTileBox {
                        index: tile_index,
                        label: item.label.clone(),
                        subtitle: item.subtitle.clone(),
                        icon: item.icon.clone(),
                        show_icon,
                        show_label,
                        active: item.active,
                        x,
                        y,
                        width: tile_w,
                        height: tile_h,
                        action: item.action.clone(),
                    });
                    tile_index += 1;
                }
            }
            let rows = tile_index.div_ceil(effective_cols);
            cursor_y +=
                (rows as f32) * tile_h + ((rows.saturating_sub(1)) as f32) * TILE_GAP_Y;
        }
        OverlayStyle::SectionedGrid | OverlayStyle::Radial | OverlayStyle::Pie => {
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
                    let x = OUTER_PADDING + (col as f32) * (tile_w + TILE_GAP_X);
                    let y = cursor_y + (row as f32) * (tile_h + TILE_GAP_Y);
                    let (show_icon, show_label) =
                        resolve_tile_display(req.grid.tile_display, item.icon.is_some(), tile_w);
                    tiles.push(GridTileBox {
                        index: tile_index,
                        label: item.label.clone(),
                        subtitle: item.subtitle.clone(),
                        icon: item.icon.clone(),
                        show_icon,
                        show_label,
                        active: item.active,
                        x,
                        y,
                        width: tile_w,
                        height: tile_h,
                        action: item.action.clone(),
                    });
                    tile_index += 1;
                }

                let rows = sec.items.len().div_ceil(effective_cols);
                cursor_y +=
                    (rows as f32) * tile_h + ((rows.saturating_sub(1)) as f32) * TILE_GAP_Y;
            }
        }
    }

    let total_height = cursor_y + OUTER_PADDING;

    GridLayout {
        width: total_width,
        height: total_height,
        min_width,
        min_height,
        effective_columns: effective_cols,
        headers,
        separators,
        tiles,
    }
}

/// Interactive resize edge or corner of a resizable HUD window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResizeEdge {
    N,
    S,
    E,
    W,
    NE,
    NW,
    SE,
    SW,
}

/// Hit-tests surface-local pointer coordinates `(x, y)` against the resize
/// borders and corners of a `(width, height)` window.
///
/// Corners take precedence within `corner` pixels of two adjacent edges;
/// cardinal edges match within `border` pixels of a single edge. Returns `None`
/// for interior points or coordinates outside the window.
pub fn hit_test_resize_edge(
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    border: f32,
    corner: f32,
) -> Option<ResizeEdge> {
    if width <= 0.0 || height <= 0.0 || x < 0.0 || y < 0.0 || x > width || y > height {
        return None;
    }

    let eff_border = border.max(0.0).min(width / 4.0).min(height / 4.0);
    let eff_corner_x = corner.max(eff_border).min(width / 3.0);
    let eff_corner_y = corner.max(eff_border).min(height / 3.0);

    let on_left_border = x <= eff_border;
    let on_right_border = x >= width - eff_border;
    let on_top_border = y <= eff_border;
    let on_bottom_border = y >= height - eff_border;

    if !(on_left_border || on_right_border || on_top_border || on_bottom_border) {
        return None;
    }

    let near_left = x <= eff_corner_x;
    let near_right = x >= width - eff_corner_x;
    let near_top = y <= eff_corner_y;
    let near_bottom = y >= height - eff_corner_y;

    match (near_left, near_right, near_top, near_bottom) {
        (true, _, true, _) => Some(ResizeEdge::NW),
        (_, true, true, _) => Some(ResizeEdge::NE),
        (true, _, _, true) => Some(ResizeEdge::SW),
        (_, true, _, true) => Some(ResizeEdge::SE),
        _ if on_top_border => Some(ResizeEdge::N),
        _ if on_bottom_border => Some(ResizeEdge::S),
        _ if on_left_border => Some(ResizeEdge::W),
        _ if on_right_border => Some(ResizeEdge::E),
        _ => None,
    }
}

/// Returns `true` when surface-local `(x, y)` lies in the top chrome button
/// zones of a pinned HUD of width `width` (top-left Lock/Unlock always, plus
/// top-right Reset/Close when unlocked).
pub fn is_point_on_pinned_chrome_buttons(x: f32, y: f32, width: f32, locked: bool) -> bool {
    if width <= 0.0 || y < 0.0 || y >= PINNED_BAR_HEIGHT || x < 0.0 || x > width {
        return false;
    }
    x <= PINNED_LEFT_CHROME_WIDTH
        || (!locked && x >= (width - PINNED_RIGHT_CHROME_WIDTH).max(0.0))
}

/// Hit-tests a pinned HUD's 8 resize edges/corners while respecting lock state
/// and giving priority to the top chrome button zones so clicking
/// Lock/Reset/Close never accidentally initiates a resize.
pub fn hit_test_pinned_resize_edge(
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    locked: bool,
) -> Option<ResizeEdge> {
    if locked || is_point_on_pinned_chrome_buttons(x, y, width, false) {
        return None;
    }
    hit_test_resize_edge(
        x,
        y,
        width,
        height,
        RESIZE_BORDER_THICKNESS,
        RESIZE_CORNER_SIZE,
    )
}

/// Computes the new `(x, y, width, height)` rectangle when dragging `edge` by
/// `(dx, dy)` from `start_rect = (x, y, width, height)`, anchoring the opposite
/// edge(s) and clamping to `min_size`, `max_size`, and
/// `work_area = (left, top, right, bottom)`.
pub fn compute_resized_rect(
    start_rect: (i32, i32, i32, i32),
    edge: ResizeEdge,
    dx: i32,
    dy: i32,
    min_size: (i32, i32),
    max_size: (i32, i32),
    work_area: (i32, i32, i32, i32),
) -> (i32, i32, i32, i32) {
    let (start_x, start_y, start_w, start_h) = start_rect;
    let (work_left, work_top, work_right, work_bottom) = work_area;
    let min_w = min_size.0.max(1);
    let min_h = min_size.1.max(1);
    let max_w = max_size.0.max(min_w);
    let max_h = max_size.1.max(min_h);

    let mut left = start_x;
    let mut top = start_y;
    let mut right = start_x + start_w.max(min_w);
    let mut bottom = start_y + start_h.max(min_h);

    match edge {
        ResizeEdge::W | ResizeEdge::NW | ResizeEdge::SW => {
            let min_left = work_left.max(right - max_w);
            let max_left = (right - min_w).max(min_left);
            left = (start_x + dx).clamp(min_left, max_left);
        }
        ResizeEdge::E | ResizeEdge::NE | ResizeEdge::SE => {
            let min_right = left + min_w;
            let max_right = work_right.min(left + max_w).max(min_right);
            right = (right + dx).clamp(min_right, max_right);
        }
        ResizeEdge::N | ResizeEdge::S => {}
    }

    match edge {
        ResizeEdge::N | ResizeEdge::NW | ResizeEdge::NE => {
            let min_top = work_top.max(bottom - max_h);
            let max_top = (bottom - min_h).max(min_top);
            top = (start_y + dy).clamp(min_top, max_top);
        }
        ResizeEdge::S | ResizeEdge::SW | ResizeEdge::SE => {
            let min_bottom = top + min_h;
            let max_bottom = work_bottom.min(top + max_h).max(min_bottom);
            bottom = (bottom + dy).clamp(min_bottom, max_bottom);
        }
        ResizeEdge::E | ResizeEdge::W => {}
    }

    (left, top, right - left, bottom - top)
}

/// Anchors the opposite edge(s) of a resized rectangle after layout clamping
/// produces `(actual_w, actual_h)` that may differ from the requested drag size
/// (for example when reflow changes row count), keeping the result inside
/// `work_area = (left, top, right, bottom)`.
pub fn anchor_resized_origin(
    start_rect: (i32, i32, i32, i32),
    edge: ResizeEdge,
    actual_w: i32,
    actual_h: i32,
    work_area: (i32, i32, i32, i32),
) -> (i32, i32) {
    let (start_x, start_y, start_w, start_h) = start_rect;
    let raw_x = match edge {
        ResizeEdge::W | ResizeEdge::NW | ResizeEdge::SW => start_x + start_w - actual_w,
        _ => start_x,
    };
    let raw_y = match edge {
        ResizeEdge::N | ResizeEdge::NW | ResizeEdge::NE => start_y + start_h - actual_h,
        _ => start_y,
    };
    clamp_top_left_origin((raw_x, raw_y), actual_w, actual_h, work_area)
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
    use crate::config::{DEFAULT_GRID_TILE_HEIGHT, DEFAULT_GRID_TILE_WIDTH};

    const TILE_WIDTH: f32 = DEFAULT_GRID_TILE_WIDTH as f32;
    const TILE_HEIGHT: f32 = DEFAULT_GRID_TILE_HEIGHT as f32;

    fn sample_sections() -> Vec<OverlaySection> {
        vec![
            OverlaySection {
                title: "PCs".to_string(),
                items: vec![
                    OverlayItem {
                        label: "Home".to_string(),
                        subtitle: "Local".to_string(),
                        icon: Some("home".to_string()),
                        active: true,
                        action: OverlayAction::ReturnHome,
                    },
                    OverlayItem {
                        label: "Windows".to_string(),
                        subtitle: "Online".to_string(),
                        icon: Some("device-desktop".to_string()),
                        active: false,
                        action: OverlayAction::GoToPeer("windows".to_string()),
                    },
                    OverlayItem {
                        label: "Mac".to_string(),
                        subtitle: "Offline".to_string(),
                        icon: None,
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
                    icon: Some("toggle-left".to_string()),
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
        assert_eq!(layout.effective_columns, 2);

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
        assert_eq!(layout.headers[1].y, OUTER_PADDING + sec0_h + sep_h);
    }

    #[test]
    fn reflow_resize_adapts_columns_and_compact_icon_only_display() {
        let sections = sample_sections();

        // Wide target -> reflows all 4 items in flat Grid into 4 columns.
        let wide = compute_grid_layout_for_request(
            &sections,
            GridLayoutRequest {
                style: OverlayStyle::Grid,
                columns: 2,
                grid: GridOverlayConfig {
                    resize_mode: GridResizeMode::Reflow,
                    tile_display: TileDisplayMode::Auto,
                    ..GridOverlayConfig::default()
                },
                pinned: true,
                target_size: Some((620.0, 80.0)),
            },
        );
        assert_eq!(wide.effective_columns, 4);
        assert!((wide.width - 620.0).abs() < 0.01);
        assert!(wide.tiles[0].show_icon && wide.tiles[0].show_label);

        // Narrow target (< COMPACT_TILE_WIDTH_THRESHOLD) -> 1 column, icon-only for items with icons.
        let narrow = compute_grid_layout_for_request(
            &sections,
            GridLayoutRequest {
                style: OverlayStyle::Grid,
                columns: 2,
                grid: GridOverlayConfig {
                    resize_mode: GridResizeMode::Reflow,
                    tile_display: TileDisplayMode::Auto,
                    ..GridOverlayConfig::default()
                },
                pinned: true,
                target_size: Some((80.0, 200.0)),
            },
        );
        assert_eq!(narrow.effective_columns, 1);
        // 80 - 24 = 56px tile width (< 76px threshold)
        assert!((narrow.tiles[0].width - 56.0).abs() < 0.01);
        assert!(narrow.tiles[0].show_icon);
        assert!(!narrow.tiles[0].show_label);
        // Item 2 ("Mac") has no icon -> keeps label so it is not blank.
        assert!(!narrow.tiles[2].show_icon);
        assert!(narrow.tiles[2].show_label);
    }

    #[test]
    fn scale_resize_keeps_columns_fixed_and_scales_tile_dimensions() {
        let sections = sample_sections();
        let layout = compute_grid_layout_for_request(
            &sections,
            GridLayoutRequest {
                style: OverlayStyle::Grid,
                columns: 2,
                grid: GridOverlayConfig {
                    resize_mode: GridResizeMode::Scale,
                    tile_display: TileDisplayMode::IconLabel,
                    ..GridOverlayConfig::default()
                },
                pinned: false,
                target_size: Some((500.0, 180.0)),
            },
        );

        assert_eq!(layout.effective_columns, 2);
        assert!((layout.width - 500.0).abs() < 0.01);
        // Tile width = (500 - 24 - 8) / 2 = 234.0
        assert!((layout.tiles[0].width - 234.0).abs() < 0.01);
        // Fixed height = 24 + 8 = 32; 2 rows -> (180 - 32) / 2 = 74.0
        assert!((layout.tiles[0].height - 74.0).abs() < 0.01);
        assert!((layout.height - 180.0).abs() < 0.01);

        // Clamps height when target height is huge (tiles capped at MAX_GRID_TILE_HEIGHT).
        let huge = compute_grid_layout_for_request(
            &sections,
            GridLayoutRequest {
                style: OverlayStyle::Grid,
                columns: 2,
                grid: GridOverlayConfig {
                    resize_mode: GridResizeMode::Scale,
                    ..GridOverlayConfig::default()
                },
                pinned: false,
                target_size: Some((400.0, 999.0)),
            },
        );
        assert_eq!(huge.tiles[0].height, MAX_TILE_H);
    }

    #[test]
    fn tile_display_modes_resolve_correctly() {
        let sections = sample_sections();
        let icon_only = compute_grid_layout_for_request(
            &sections,
            GridLayoutRequest {
                style: OverlayStyle::Grid,
                columns: 2,
                grid: GridOverlayConfig {
                    tile_display: TileDisplayMode::IconOnly,
                    ..GridOverlayConfig::default()
                },
                pinned: false,
                target_size: None,
            },
        );
        assert!(icon_only.tiles[0].show_icon && !icon_only.tiles[0].show_label);
        assert!(!icon_only.tiles[2].show_icon && icon_only.tiles[2].show_label);

        let label_only = compute_grid_layout_for_request(
            &sections,
            GridLayoutRequest {
                style: OverlayStyle::Grid,
                columns: 2,
                grid: GridOverlayConfig {
                    tile_display: TileDisplayMode::LabelOnly,
                    ..GridOverlayConfig::default()
                },
                pinned: false,
                target_size: None,
            },
        );
        assert!(!label_only.tiles[0].show_icon && label_only.tiles[0].show_label);
    }

    #[test]
    fn hit_test_resize_edge_detects_all_edges_corners_and_interior() {
        let (w, h) = (300.0, 200.0);
        let (b, c) = (RESIZE_BORDER_THICKNESS, RESIZE_CORNER_SIZE);

        assert_eq!(hit_test_resize_edge(2.0, 2.0, w, h, b, c), Some(ResizeEdge::NW));
        assert_eq!(hit_test_resize_edge(298.0, 2.0, w, h, b, c), Some(ResizeEdge::NE));
        assert_eq!(hit_test_resize_edge(2.0, 198.0, w, h, b, c), Some(ResizeEdge::SW));
        assert_eq!(hit_test_resize_edge(298.0, 198.0, w, h, b, c), Some(ResizeEdge::SE));

        assert_eq!(hit_test_resize_edge(150.0, 2.0, w, h, b, c), Some(ResizeEdge::N));
        assert_eq!(hit_test_resize_edge(150.0, 198.0, w, h, b, c), Some(ResizeEdge::S));
        assert_eq!(hit_test_resize_edge(2.0, 100.0, w, h, b, c), Some(ResizeEdge::W));
        assert_eq!(hit_test_resize_edge(298.0, 100.0, w, h, b, c), Some(ResizeEdge::E));

        assert_eq!(hit_test_resize_edge(150.0, 100.0, w, h, b, c), None);
        assert_eq!(hit_test_resize_edge(-1.0, 10.0, w, h, b, c), None);
        assert_eq!(hit_test_resize_edge(301.0, 10.0, w, h, b, c), None);
    }

    #[test]
    fn compute_resized_rect_anchors_opposite_edges_and_clamps_bounds() {
        let work = (0, 32, 1920, 1080);
        let start = (400, 200, 300, 200);
        let min_s = (100, 80);
        let max_s = (800, 600);

        // Dragging SE expands right and bottom.
        assert_eq!(
            compute_resized_rect(start, ResizeEdge::SE, 50, 40, min_s, max_s, work),
            (400, 200, 350, 240)
        );

        // Dragging NW past min_size clamps against anchored bottom-right (700, 400).
        assert_eq!(
            compute_resized_rect(start, ResizeEdge::NW, 500, 500, min_s, max_s, work),
            (600, 320, 100, 80)
        );

        // Dragging N past work_area top (32) clamps to top = 32, preserving bottom = 400.
        assert_eq!(
            compute_resized_rect(start, ResizeEdge::N, 0, -300, min_s, max_s, work),
            (400, 32, 300, 368)
        );

        // Dragging W past max_size clamps width to 800, preserving right = 700.
        assert_eq!(
            compute_resized_rect((600, 200, 300, 200), ResizeEdge::W, -700, 0, min_s, max_s, work),
            (100, 200, 800, 200)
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
    fn pinned_grid_layout_reserves_top_bar_and_clamps_origin() {
        let sections = sample_sections();
        let popup = compute_grid_layout(&sections, OverlayStyle::SectionedGrid, 2);
        let pinned = compute_pinned_grid_layout(&sections, OverlayStyle::SectionedGrid, 2);

        let expected_shift = (PINNED_BAR_HEIGHT + PINNED_BAR_GAP) - OUTER_PADDING;
        assert_eq!(pinned.width, popup.width);
        assert_eq!(pinned.height, popup.height + expected_shift);
        assert_eq!(pinned.headers[0].y, PINNED_BAR_HEIGHT + PINNED_BAR_GAP);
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

    #[test]
    fn pinned_chrome_buttons_take_priority_over_resize_edges_and_lock_disables_resize() {
        let w = 240.0;
        let h = 160.0;

        // Top-left Lock/Unlock button area (x <= 28) must NOT start NW or N resize.
        assert!(is_point_on_pinned_chrome_buttons(4.0, 2.0, w, false));
        assert!(is_point_on_pinned_chrome_buttons(26.0, 12.0, w, false));
        assert_eq!(hit_test_pinned_resize_edge(3.0, 3.0, w, h, false), None);

        // Top-right Settings/Reset/Close button area (x >= w - 76) must NOT start NE or N resize.
        assert!(is_point_on_pinned_chrome_buttons(236.0, 2.0, w, false));
        assert_eq!(hit_test_pinned_resize_edge(236.0, 2.0, w, h, false), None);
        assert!(is_point_on_pinned_chrome_buttons(168.0, 3.0, w, false));
        assert_eq!(hit_test_pinned_resize_edge(168.0, 3.0, w, h, false), None);

        // Top edge between left and right chrome zones still triggers N resize.
        assert!(!is_point_on_pinned_chrome_buttons(120.0, 3.0, w, false));
        assert_eq!(
            hit_test_pinned_resize_edge(120.0, 3.0, w, h, false),
            Some(ResizeEdge::N)
        );

        // Bottom-left and bottom-right corners still trigger SW and SE resize.
        assert_eq!(
            hit_test_pinned_resize_edge(3.0, 158.0, w, h, false),
            Some(ResizeEdge::SW)
        );
        assert_eq!(
            hit_test_pinned_resize_edge(238.0, 158.0, w, h, false),
            Some(ResizeEdge::SE)
        );

        // Left and right edges below the top chrome bar still trigger W and E resize.
        assert_eq!(
            hit_test_pinned_resize_edge(2.0, PINNED_BAR_HEIGHT + 4.0, w, h, false),
            Some(ResizeEdge::W)
        );
        assert_eq!(
            hit_test_pinned_resize_edge(238.0, PINNED_BAR_HEIGHT + 4.0, w, h, false),
            Some(ResizeEdge::E)
        );

        // When locked, all resize edges/corners are disabled; only the top-left lock button matches chrome.
        assert_eq!(hit_test_pinned_resize_edge(3.0, 158.0, w, h, true), None);
        assert_eq!(hit_test_pinned_resize_edge(238.0, 158.0, w, h, true), None);
        assert!(is_point_on_pinned_chrome_buttons(12.0, 10.0, w, true));
        assert!(!is_point_on_pinned_chrome_buttons(225.0, 10.0, w, true));
        assert!(!is_point_on_pinned_chrome_buttons(190.0, 10.0, w, true));
    }

    #[test]
    fn anchor_resized_origin_preserves_opposite_edges_after_layout_clamping() {
        let start = (400, 200, 300, 200);
        let work = (0, 32, 1920, 1080);

        // West resize that reflowed to 220px wide keeps right edge at 700 -> x = 480.
        assert_eq!(
            anchor_resized_origin(start, ResizeEdge::W, 220, 200, work),
            (480, 200)
        );
        // North-West resize that ended up 250x240 keeps bottom-right at (700, 400) -> (450, 160).
        assert_eq!(
            anchor_resized_origin(start, ResizeEdge::NW, 250, 240, work),
            (450, 160)
        );
        // South-East resize keeps top-left at (400, 200).
        assert_eq!(
            anchor_resized_origin(start, ResizeEdge::SE, 360, 260, work),
            (400, 200)
        );
    }
}
