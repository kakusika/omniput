//! The card with the files that have arrived: what it shows, where it is, and
//! when it comes and goes. The same on every platform; the backends only provide
//! the window and the drag.

use std::path::Path;
use std::time::{Duration, Instant};

use slint::{Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

use crate::engine::{DropUiSnapshot, EdgeSpot};
use crate::inbox::InboxFile;
use crate::storage::{format_bytes, is_image_path};
use crate::zone::zone_side;
use crate::{DropInboxCard, InboxRow};

/// Rows the card shows; the rest is only counted.
const MAX_ROWS: usize = 4;
const WIDTH: i32 = 300;
/// With the padding above it.
const HEADER: i32 = 58;
const ROW: i32 = 48;
const MORE: i32 = 24;
const END: i32 = 8;

/// Where the window is and how large.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub spot: EdgeSpot,
    pub size: (i32, i32),
}

pub struct Card {
    exit: Duration,
    placement: Option<Placement>,
    /// Files the rows were made for.
    shown: Vec<InboxFile>,
    /// When it began to leave.
    leaving: Option<Instant>,
    /// The window has shown its first, empty frame, from which it can move.
    ready: bool,
}

impl Card {
    pub fn new(exit: Duration) -> Self {
        Self {
            exit,
            placement: None,
            shown: Vec::new(),
            leaving: None,
            ready: false,
        }
    }

    /// Where the window has to be; `None` for no window.
    pub fn placement(&self) -> Option<&Placement> {
        self.placement.as_ref()
    }

    /// The window at [`Self::placement`] has been drawn once.
    pub fn window_ready(&mut self) {
        self.ready = true;
    }

    /// Follows the inbox. Returns `true` when the rows changed.
    fn update(&mut self, snap: &DropUiSnapshot, now: Instant) -> bool {
        let spot = snap.inbox_spot.as_ref().filter(|_| !snap.inbox.is_empty());
        let Some(spot) = spot else {
            // It leaves with the rows it had.
            if self.placement.is_some() {
                let since = *self.leaving.get_or_insert(now);
                if now >= since + self.exit {
                    self.placement = None;
                    self.shown.clear();
                }
            }
            return false;
        };
        self.leaving = None;
        if self.placement.as_ref().map(|p| &p.spot) != Some(spot) {
            self.ready = false;
        }
        self.placement = Some(Placement {
            spot: spot.clone(),
            size: size_for(snap.inbox.len()),
        });
        let changed = self.shown != snap.inbox;
        if changed {
            self.shown.clone_from(&snap.inbox);
        }
        changed
    }

    /// Follows the inbox and hands it to the window.
    pub fn show(&mut self, ui: &DropInboxCard, snap: &DropUiSnapshot, now: Instant) {
        let changed = self.update(snap, now);
        let Some(placement) = &self.placement else {
            return;
        };
        ui.set_side(zone_side(placement.spot.edge.side));
        ui.set_still(!self.ready);
        ui.set_open(self.ready && self.leaving.is_none());
        ui.set_card_height(placement.size.1 as f32);
        ui.set_error(SharedString::from(snap.inbox_error.as_str()));
        if changed {
            ui.set_heading(SharedString::from(title(&self.shown)));
            ui.set_total(self.shown.len() as i32);
            let rows: Vec<InboxRow> = self.shown.iter().take(MAX_ROWS).map(row).collect();
            ui.set_more(self.shown.len().saturating_sub(MAX_ROWS) as i32);
            ui.set_rows(ModelRc::new(VecModel::from(rows)));
        }
    }
}

fn size_for(files: usize) -> (i32, i32) {
    let more = if files > MAX_ROWS { MORE } else { 0 };
    let rows = files.min(MAX_ROWS) as i32;
    (WIDTH, HEADER + rows * ROW + more + END)
}

fn title(files: &[InboxFile]) -> String {
    let count = match files.len() {
        1 => "1 file".to_string(),
        n => format!("{n} files"),
    };
    let Some(first) = files.first() else {
        return count;
    };
    let same_pc = |f: &InboxFile| f.peer_fingerprint == first.peer_fingerprint;
    if files.iter().all(same_pc) {
        format!("{count} from {}", first.peer_name)
    } else {
        count
    }
}

fn row(file: &InboxFile) -> InboxRow {
    let thumbnail = is_image_path(&file.path)
        .then(|| load_thumbnail(&file.path))
        .flatten();
    InboxRow {
        id: SharedString::from(file.id.as_str()),
        name: SharedString::from(file.file_name.as_str()),
        detail: SharedString::from(format_bytes(file.size)),
        has_thumbnail: thumbnail.is_some(),
        thumbnail: thumbnail.unwrap_or_default(),
    }
}

fn load_thumbnail(path: &Path) -> Option<Image> {
    let image = image::load_from_memory(&std::fs::read(path).ok()?).ok()?;
    let small = image.thumbnail(96, 96).to_rgba8();
    let (w, h) = small.dimensions();
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    buffer.make_mut_bytes().copy_from_slice(small.as_raw());
    Some(Image::from_rgba8(buffer))
}

/// The files a drag or a button with `id` means: that one, or all for an empty
/// `id`.
pub fn meant<'a>(files: &'a [InboxFile], id: &str) -> Vec<&'a InboxFile> {
    files
        .iter()
        .filter(|f| id.is_empty() || f.id == id)
        .collect()
}

/// The IDs of what [`meant`] returns.
pub fn meant_ids(files: &[InboxFile], id: &str) -> Vec<String> {
    meant(files, id).iter().map(|f| f.id.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::edge;
    use omniput_module_sdk::LayoutDirection;

    fn file(id: &str, peer: &str) -> InboxFile {
        InboxFile {
            id: id.into(),
            peer_name: peer.into(),
            peer_fingerprint: format!("fp-{peer}"),
            file_name: "a.txt".into(),
            size: 1,
            path: "/nowhere/a.txt".into(),
        }
    }

    #[test]
    fn the_card_grows_with_its_files_and_leaves_with_what_it_had() {
        let mut card = Card::new(Duration::from_millis(180));
        let start = Instant::now();
        let mut snap = DropUiSnapshot {
            inbox: vec![file("1", "win")],
            inbox_spot: Some(EdgeSpot {
                edge: edge(LayoutDirection::Right),
                at: 500,
            }),
            ..DropUiSnapshot::default()
        };
        assert!(card.update(&snap, start));
        card.window_ready();
        let small = card.placement().unwrap().size.1;
        assert!(!card.update(&snap, start));
        // More files enlarge it in place, up to a limit.
        snap.inbox = (0..9).map(|i| file(&i.to_string(), "win")).collect();
        assert!(card.update(&snap, start) && card.ready);
        let large = card.placement().unwrap().size.1;
        assert_eq!(large - small, 3 * ROW + MORE);

        snap.inbox.clear();
        assert!(!card.update(&snap, start));
        assert_eq!(card.shown.len(), 9);
        let _ = card.update(&snap, start + Duration::from_millis(180));
        assert!(card.placement().is_none());
    }

    #[test]
    fn a_drag_takes_one_file_or_all() {
        let files = [file("2", "win"), file("1", "mac")];
        assert_eq!(meant(&files, "1"), [&files[1]]);
        assert_eq!(meant(&files, "").len(), 2);
        assert_eq!(title(&files), "2 files");
        assert_eq!(title(&files[..1]), "1 file from win");
    }
}
