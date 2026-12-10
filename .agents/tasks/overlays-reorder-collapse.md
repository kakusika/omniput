# Task: Overlays page — collapsible sections, drag reorder, unified icon placement

Talk to the author in Japanese; code English. Never commit `.agents/`. Propose
commit messages first; push only when told. Never defer design decisions.

Depends on origiri work (origiri `.agents/tasks/card-disclosure-overflow-reorder.md`):
Card, DisclosureButton, OverflowMenuButton, ReorderList/ReorderItem, Section
rebuilt. Build omniput against the local origiri with
`cargo ... --config <scratchpad>/origiri-local.toml` (a [patch] of every origiri
git crate to ../origiri-frameworks paths; recreate it if the scratchpad was
wiped: origiri, origiri-build, origiri-keyboard (views/keyboard),
origiri-overlay (views/overlay), origiri-theme, origiri-windows). That rewrites
Cargo.lock to path sources: after origiri is pushed, `jj restore Cargo.lock` +
`cargo update -p origiri` before committing.

## Decisions (author, 2026-12-11)

1. Section rename moves to the inspector; sections become selectable.
2. Remove the up/down arrow buttons; reorder by drag + Alt+Up/Down.
3. Tiles can be dragged into another section.
4. Delete goes into a "⋯" OverflowMenuButton (sections and tiles).
5. Shared parts live in origiri (see its task). Header click selects (case A);
   only the DisclosureButton collapses.
- Header order convention: `[icon] [title/subtitle] … [badges] [switch]
  [actions] [⋯] [chevron]`.

Current code: `apps/gui/ui/components/overlay_section_editor.slint`
(header: AppTextField title, chevron-up/down, plus, trash; tiles: icon, label,
subtitle, badge, chevron-up/down, trash), used in `apps/gui/ui/pages/overlays.slint`
~270 (callbacks renamed/moved/add-item/deleted/item-selected/item-moved/
item-deleted); Rust side in `apps/gui/src/overlay_editor.rs` + main.rs wiring.

Author 2026-12-11: NO backward compatibility; long-term beauty. origiri side:
`MenuButton` (replaces HamburgerButton; "⋯" = TablerIcons.dots, set
accessible-label), `Card`, `DisclosureButton`, `ReorderList { list:int, kind,
count }` / `ReorderItem { list:int, index, kind, grip-row-height; moved(to-list,
to-index) — final index, emitted by the source item; Alt+Up/Down emit index∓1,
caller clamps }`, `BadgeItem` (was SectionBadge). Not yet committed in origiri.

DONE (uncommitted) in omniput `apps/gui/src/overlay_editor.rs`:
`OverlaySelection { Section(usize), Item(usize, usize) }` replaces
selected_section/selected_item (`selection: Option<_>`), `index_after_move`,
`select_section`, `move_section(from, to)`, `move_item(from_sec, from_item,
to_sec, to_item)` (cross-section, clamps), delete_* remap the selection; tests
updated + 2 new. NOT yet compiled.

STATUS 2026-12-11: A-F all implemented (uncommitted): types.slint
`expanded`; OverlaySectionDraft.collapsed + set_section_expanded; main.rs
selection/section props + select-section/set-section-expanded/4-arg
move-item; main.slint + overlays.slint wiring, "Selected Section" inspector
(Title field) shown while a section is selected; overlay_section_editor.slint
rewritten (inherits ReorderItem, Card, MenuButton ⋯, DisclosureButton, tiles
in ReorderList list=index+1). cargo check/test(40 ok)/clippy clean against
local origiri; dist/windows/omniput-gui.exe built. WAITING for the author's
Windows check (drag sections/tiles incl. cross-section, Alt+Up/Down, fold,
⋯ delete, select section -> rename in inspector).

REDESIGN round (2026-12-11, after "ゴミ" feedback): editor now uses origiri
Card{selected} + DisclosureHeader{label, collapsible, selectable, selected,
expanded<=>, select, toggled} with ReorderHandle first in the header and first
in each tile row; no DisclosureButton, no gutter grip. gui check/test (40)
OK; dist/windows/omniput-gui.exe rebuilt (06:40). WAITING for the author.

ROUND 3: editor uses Card{selected, expanded, collapsed-height: header.height}
+ header := DisclosureHeader (no metric overrides) + body VerticalLayout
(visible: expanded, padding header.inset, spacing medium); ReorderItems carry
accessible-label. dist exe rebuilt 08:04. Open question to the author: the grip
first in the header shifts the title right of the body's left edge.
Event handling reported "very unstable" by the author — investigate later.

FOLD-STATE FIX (author: sections reopened seconds after folding): cause =
fold state lived in OverlaySectionDraft and the clean draft is replaced from
the daemon on every status update (main.rs ~329 sync_from_daemon_if_clean).
Fixed (author chose A): OverlaySectionDraft.collapsed REMOVED; editor-level
`collapsed_sections: BTreeSet<(overlay id, section index)>` carried across
reloads, remapped by move_section/delete_section/delete overlay/set_overlay_id,
pruned in clamp_selection; `is_section_collapsed(i)` feeds the rows. Test
folded_sections_survive_reloads_and_follow_moves; 41 tests pass; exe 08:4x.

LATER ROUNDS (2026-12-11):
- Overlays cards: header height 40 (target-min + 2*medium), leading inset
  spacing-small (= tile rows), trailing inset spacing-medium; body padding
  spacing-medium. DisclosureHeader now takes `leading-inset` /
  `trailing-inset` (+ height) from its container; Section owns its metrics.
- 3 s focus loss: ipc.rs refresh_full_state returned true unconditionally ->
  now `*state != before`. All 24 list models now go through
  apps/gui/src/model_sync.rs `sync_rows(current, rows)` (in-place VecModel
  update; nested models reuse the replaced row's model). 42 tests pass,
  clippy clean, exe rebuilt.

(original plan below)
REMAINING omniput work:
A. ui/types.slint OverlayCanvasSectionRow + `expanded: bool`.
B. overlay_editor.rs: OverlaySectionDraft gets editor-only `collapsed: bool`
   (not serialized; moves with its section) + `set_section_expanded(sec, bool)`
   (not dirty). Check how drafts serialize/compare first.
C. main.rs: rows `expanded: !sec.collapsed`; selection -> window props
   (`ov-ed-selected-section` int (-1 none) + `ov-ed-selected-section-title`,
   item props from Item(..)); callbacks ov-ed-select-section(int),
   ov-ed-move-section(from,to), ov-ed-move-item(from-sec,from,to-sec,to),
   ov-ed-set-section-expanded(int,bool); main.rs:961 uses editor.selected_item.
D. ui/main.slint (props ~96-100, callbacks ~224-229, page wiring ~490-540) and
   ui/pages/overlays.slint (callbacks ~83-91, list ~270, inspector "Selected
   Item" ~645): new "Section" inspector block with the title field when a
   section is selected.
E. components/overlay_section_editor.slint rewrite: ReorderItem(list -1? use
   list 0 for sections, kind "overlay-section") > Card { header TouchArea
   selects (selected fill), title Text, IconButton plus "Add item",
   MenuButton dots [Delete section], DisclosureButton } body: ReorderList(list
   sec+1, kind "overlay-tile", count) > ReorderItem > tile row (icon,
   title/subtitle, badge, MenuButton [Delete]). No arrows. Item moved ->
   move-item(sec, i, to-list-1, to).
F. overlays.slint: sections in ReorderList(list 0, kind "overlay-section").

## Steps

- [ ] 1. (after origiri parts exist) Composition: ReorderList("sections",
       accepts "overlay-section") > ReorderItem > Card { header: select on
       click, title text, IconButton "+", OverflowMenuButton [Delete],
       DisclosureButton } body: ReorderList("section-<n>", accepts
       "overlay-tile") > ReorderItem > tile row (icon, title, subtitle, badge,
       OverflowMenuButton [Delete]).
- [ ] 2. Rust: select-section, section inspector (title field), move-section
       (from,to), move-item(from-sec, from, to-sec, to) incl. cross-section,
       per-section expanded (UI state kept across model refreshes, not saved).
- [ ] 3. Remove arrows; build/test; author checks on Windows.
- [ ] 4. After origiri push: lock re-resolve, propose commit.
