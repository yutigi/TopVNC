//! The APPS tab of the F8 panel, where one of the host's app windows is
//! chosen from a list or from cards with pictures of the windows, and what
//! the viewer says while the chosen one is not live. See
//! `specs/026-window-streaming/spec.md` and
//! `specs/027-window-preview-cards/spec.md`.

use crate::ui::{ACCENT, BG, BORDER, Box2, Canvas, ERROR, MUTED, PANEL, SETTINGS_PANEL, TEXT};
use std::sync::Arc;
use std::time::{Duration, Instant};
use topvnc::{HostWindow, ServedDisplays, ServedWindow, WindowPreview, WindowState};

/// The line with the note about sharing and the LIST and CARDS buttons.
const HEADER_Y: usize = 60;
const HEADER_HEIGHT: usize = 28;
const LIST_BUTTON_WIDTH: usize = 72;
const CARDS_BUTTON_WIDTH: usize = 84;
/// The first row, which is the desktop. The windows follow below.
const ROW_Y: usize = 96;
const ROW_HEIGHT: usize = 56;
const ROW_STEP: usize = 62;
/// Between the panel's frame and its rows.
const MARGIN: usize = 16;
/// Titles are long: the list is as wide as the viewer allows, up to this.
const MAX_WIDTH: usize = 720;
/// Cards are as wide as the viewer allows, up to this, for more of them
/// side by side.
const MAX_CARDS_WIDTH: usize = 1040;
/// The most windows the list shows without scrolling, in a viewer tall
/// enough.
const MAX_SHOWN: usize = 12;
/// The most rows of cards shown without scrolling.
const MAX_CARD_ROWS: usize = 4;
/// Cards are at least this wide; they grow to fill the panel's width.
const CARD_MIN_WIDTH: usize = 200;
const CARD_GAP: usize = 12;
/// Between a card's frame and its picture.
const CARD_PADDING: usize = 8;
/// Below the picture: the app's name and the title.
const CARD_TEXT_HEIGHT: usize = 50;
/// The lowest picture area, in a viewer too short for whole cards.
const CARD_MIN_PICTURE_HEIGHT: usize = 40;
/// The PREV and NEXT buttons, which are there only if the list scrolls.
const FOOTER_HEIGHT: usize = 42;
const FOOTER_BUTTON_WIDTH: usize = 72;
/// The square with an app's first letter.
const TILE: usize = 36;
/// The background of the row or card under the pointer.
const HOVER: u32 = 0x1f2e4a;
/// How often the pictures of the windows shown as cards are asked for
/// again while the cards stay open.
pub const PREVIEW_REFRESH: Duration = Duration::from_secs(3);

/// Whether windows can be chosen, or why not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Offer {
    Offered,
    /// Other VNC servers, older hosts, and hosts that cannot capture single
    /// windows.
    #[default]
    NotOffered,
    /// Hosts show their windows only to viewers that logged in.
    NeedsPassword,
}

/// How the windows are shown. The viewer remembers the choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum View {
    /// One row per window, with its name and title.
    List,
    /// One card per window, with a picture of it from hosts that send them.
    #[default]
    Cards,
}

impl View {
    /// The name the choice is saved as.
    pub fn name(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Cards => "cards",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Self::List, Self::Cards]
            .into_iter()
            .find(|view| view.name() == name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
    window: HostWindow,
    /// False after the window closed. Its row stays, so that the rows below
    /// do not move under the pointer.
    open: bool,
}

/// Cheap to clone and compare: the event loop passes a copy to the renderer
/// after every input event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowPicker {
    offer: Offer,
    served: Option<ServedWindow>,
    /// The list last taken over from the host.
    latest: Arc<[HostWindow]>,
    rows: Arc<Vec<Row>>,
    /// The first window shown, while the list is open.
    first: Option<usize>,
    /// The viewer's size in logical pixels, which the list adapts to.
    size: (usize, usize),
    /// The window asked for, until the host serves or refuses it.
    requested: Option<u32>,
    view: View,
    /// The host sends pictures of its windows.
    previews_offered: bool,
    /// The pictures received, by window number.
    previews: Arc<[(u32, Arc<WindowPreview>)]>,
    /// What a click where the pointer is would choose.
    hovered: Option<Click>,
}

/// What a click in the open list does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    /// Move the list by this many windows; see [`WindowPicker::scroll`].
    Scroll(isize),
    /// Go back from a window to the display served before it.
    Desktop,
    Choose(u32),
    /// Show the windows this way from now on.
    View(View),
}

/// Where the windows are drawn: `columns` side by side and `rows` of them,
/// each `width` by `height`, `gap` apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Grid {
    columns: usize,
    rows: usize,
    width: usize,
    height: usize,
    gap: usize,
    /// The height of a card's picture; 0 in the list.
    picture: usize,
}

impl Grid {
    fn capacity(self) -> usize {
        self.columns * self.rows
    }

    fn step(self) -> usize {
        self.height + self.gap
    }
}

impl WindowPicker {
    /// Take over what the host last said. Returns whether anything changed.
    pub fn update(
        &mut self,
        offer: Offer,
        served: Option<ServedWindow>,
        windows: Arc<[HostWindow]>,
    ) -> bool {
        let changed = (self.offer, self.served) != (offer, served) || self.latest != windows;
        if !changed {
            return false;
        }
        (self.offer, self.served) = (offer, served);
        self.latest = windows;
        self.merge();
        if let Some(requested) = self.requested {
            let live = ServedWindow {
                id: requested,
                state: WindowState::Live,
            };
            if served == Some(live) {
                // The choice worked.
                self.close();
            } else if !self
                .rows
                .iter()
                .any(|row| row.window.id == requested && row.open && !row.window.capture_failed)
            {
                self.requested = None;
            }
        }
        true
    }

    /// Take over the pictures the host sent, and whether it sends them.
    /// Returns whether anything changed.
    pub fn set_previews(
        &mut self,
        offered: bool,
        previews: Vec<(u32, Arc<WindowPreview>)>,
    ) -> bool {
        if self.previews_offered == offered && *self.previews == *previews {
            return false;
        }
        self.previews_offered = offered;
        self.previews = previews.into();
        true
    }

    fn preview(&self, id: u32) -> Option<&WindowPreview> {
        self.previews
            .iter()
            .find(|(known, _)| *known == id)
            .map(|(_, preview)| &**preview)
            .filter(|preview| !preview.is_empty())
    }

    /// Show the latest list without moving the windows already shown: new
    /// ones follow at the end.
    fn merge(&mut self) {
        let rows = Arc::make_mut(&mut self.rows);
        for row in rows.iter_mut() {
            match self.latest.iter().find(|window| window.id == row.window.id) {
                Some(window) => {
                    row.window = window.clone();
                    row.open = true;
                }
                None => row.open = false,
            }
        }
        for window in self.latest.iter() {
            if !rows.iter().any(|row| row.window.id == window.id) {
                rows.push(Row {
                    window: window.clone(),
                    open: true,
                });
            }
        }
    }

    pub fn offered(&self) -> bool {
        self.offer == Offer::Offered
    }

    /// The host's chosen window, or `None` while it serves a display.
    pub fn served(&self) -> Option<ServedWindow> {
        self.served
    }

    pub fn is_open(&self) -> bool {
        self.first.is_some()
    }

    /// Open the list in the host's present order, frontmost first. The
    /// caller asks the host for a new list, if it offers one.
    pub fn open(&mut self) {
        self.first = Some(0);
        self.requested = None;
        self.hovered = None;
        self.rows = Arc::default();
        self.merge();
    }

    pub fn close(&mut self) {
        self.first = None;
        self.requested = None;
        self.hovered = None;
    }

    /// Show the windows as a list or as cards, from the first one.
    pub fn set_view(&mut self, view: View) {
        if view != self.view {
            self.view = view;
            self.hovered = None;
            if self.is_open() {
                self.first = Some(0);
            }
        }
    }

    /// Lay the list out for a viewer of this size, in logical pixels.
    pub fn resize(&mut self, size: (usize, usize)) {
        self.size = size;
    }

    /// The panel's width: as wide as the viewer allows, within limits.
    fn width(&self) -> usize {
        let max = match self.view {
            View::List => MAX_WIDTH,
            View::Cards => MAX_CARDS_WIDTH,
        };
        self.size
            .0
            .saturating_sub(2 * SETTINGS_PANEL.x)
            .clamp(SETTINGS_PANEL.w, max)
    }

    /// Where the windows go below the desktop, at the viewer's size.
    fn grid(&self) -> Grid {
        // Below the desktop's row, and above the footer and the margins.
        let room = self
            .size
            .1
            .saturating_sub(ROW_Y + ROW_STEP + FOOTER_HEIGHT + MARGIN + SETTINGS_PANEL.y);
        let inner = self.width() - 2 * MARGIN;
        match self.view {
            View::List => Grid {
                columns: 1,
                rows: (room / ROW_STEP).clamp(2, MAX_SHOWN),
                width: inner,
                height: ROW_HEIGHT,
                gap: ROW_STEP - ROW_HEIGHT,
                picture: 0,
            },
            View::Cards => {
                let columns = ((inner + CARD_GAP) / (CARD_MIN_WIDTH + CARD_GAP)).max(1);
                let width = (inner - (columns - 1) * CARD_GAP) / columns;
                // Most windows are wider than tall, like displays.
                let picture = (width - 2 * CARD_PADDING) * 9 / 16;
                let height = |picture| CARD_PADDING + picture + CARD_TEXT_HEIGHT;
                let rows = (room / (height(picture) + CARD_GAP)).min(MAX_CARD_ROWS);
                // A short viewer gets one row with a lower picture.
                let picture = if rows == 0 {
                    room.saturating_sub(height(0) + CARD_GAP).clamp(
                        CARD_MIN_PICTURE_HEIGHT,
                        picture.max(CARD_MIN_PICTURE_HEIGHT),
                    )
                } else {
                    picture
                };
                Grid {
                    columns,
                    rows: rows.max(1),
                    width,
                    height: height(picture),
                    gap: CARD_GAP,
                    picture,
                }
            }
        }
    }

    /// How many windows are shown at once, if there are enough.
    fn capacity(&self) -> usize {
        self.grid().capacity()
    }

    fn scrolls(&self) -> bool {
        self.rows.len() > self.capacity()
    }

    /// The first window shown: at the start of a row of cards. It depends
    /// on the viewer's size, so that a larger viewer does not leave room
    /// unused below the last one.
    fn first(&self) -> usize {
        let grid = self.grid();
        let last = self
            .rows
            .len()
            .saturating_sub(grid.capacity())
            .div_ceil(grid.columns)
            * grid.columns;
        let first = self.first.unwrap_or(0) / grid.columns * grid.columns;
        first.min(last)
    }

    /// Move the list by this many windows, or back if negative.
    pub fn scroll(&mut self, by: isize) {
        if self.is_open() {
            let grid = self.grid();
            // Back by part of a row goes to its start.
            let first = if by < 0 {
                self.first()
                    .saturating_sub(by.unsigned_abs().next_multiple_of(grid.columns))
            } else {
                self.first().saturating_add(by.unsigned_abs())
            };
            self.first = Some(first);
            self.first = Some(self.first());
        }
    }

    /// Move the list by this many notches of the mouse wheel: a window of
    /// the list, or a row of cards, each.
    pub fn wheel(&mut self, notches: isize) {
        let columns = self.grid().columns as isize;
        self.scroll(notches.saturating_mul(columns));
    }

    /// The host was asked to serve this window.
    pub fn requested(&mut self, id: u32) {
        let live = ServedWindow {
            id,
            state: WindowState::Live,
        };
        if self.served == Some(live) {
            // The host has nothing new to announce.
            self.close();
        } else {
            self.requested = Some(id);
        }
    }

    /// The F8 panel: as large as the open list needs, or the settings.
    pub fn panel(&self) -> Box2 {
        if !self.is_open() {
            return SETTINGS_PANEL;
        }
        let grid = self.grid();
        let rows = self
            .rows
            .len()
            .clamp(1, grid.capacity())
            .div_ceil(grid.columns);
        // The gap below the last row separates it from the footer.
        let content = if self.scrolls() {
            rows * grid.step() + FOOTER_HEIGHT
        } else {
            rows * grid.step() - grid.gap
        };
        let bottom = ROW_Y + ROW_STEP + content + MARGIN;
        Box2 {
            w: self.width(),
            h: bottom - SETTINGS_PANEL.y,
            ..SETTINGS_PANEL
        }
    }

    /// Row 0 is the desktop, and the windows shown follow.
    fn row_area(&self, index: usize) -> Box2 {
        let panel = self.panel();
        let x = panel.x + MARGIN;
        let Some(index) = index.checked_sub(1) else {
            return Box2 {
                x,
                y: ROW_Y,
                w: panel.w - 2 * MARGIN,
                h: ROW_HEIGHT,
            };
        };
        let grid = self.grid();
        Box2 {
            x: x + index % grid.columns * (grid.width + grid.gap),
            y: ROW_Y + ROW_STEP + index / grid.columns * grid.step(),
            w: grid.width,
            h: grid.height,
        }
    }

    fn shown_rows(&self) -> impl Iterator<Item = (Box2, &Row)> {
        self.rows
            .iter()
            .skip(self.first())
            .take(self.capacity())
            .enumerate()
            .map(|(index, row)| (self.row_area(index + 1), row))
    }

    /// The LIST and CARDS buttons, right of the note about sharing.
    fn view_buttons(&self) -> [(Box2, View, &'static str); 2] {
        let panel = self.panel();
        let cards = Box2 {
            x: panel.x + panel.w - MARGIN - CARDS_BUTTON_WIDTH,
            y: HEADER_Y,
            w: CARDS_BUTTON_WIDTH,
            h: HEADER_HEIGHT,
        };
        let list = Box2 {
            x: cards.x - 6 - LIST_BUTTON_WIDTH,
            w: LIST_BUTTON_WIDTH,
            ..cards
        };
        [(list, View::List, "LIST"), (cards, View::Cards, "CARDS")]
    }

    /// The PREV and NEXT buttons that have somewhere to go, and by how much.
    fn scroll_buttons(&self) -> impl Iterator<Item = (Box2, &'static str, isize)> {
        let panel = self.panel();
        let next = Box2 {
            x: panel.x + panel.w - MARGIN - FOOTER_BUTTON_WIDTH,
            y: panel.y + panel.h - MARGIN - FOOTER_HEIGHT,
            w: FOOTER_BUTTON_WIDTH,
            h: FOOTER_HEIGHT,
        };
        let previous = Box2 {
            x: next.x - FOOTER_BUTTON_WIDTH - 8,
            ..next
        };
        let by = self.capacity() as isize;
        let (back, forward) = (
            self.first() > 0,
            self.first() + self.capacity() < self.rows.len(),
        );
        [(previous, "PREV", -by, back), (next, "NEXT", by, forward)]
            .into_iter()
            .filter(|(.., enabled)| *enabled)
            .map(|(area, label, by, _)| (area, label, by))
    }

    /// What a click at (`x`, `y`) in the open list does.
    pub fn click(&self, x: usize, y: usize) -> Option<Click> {
        if !self.is_open() || !self.offered() {
            return None;
        }
        if let Some((_, view, _)) = self
            .view_buttons()
            .into_iter()
            .find(|(area, ..)| area.contains(x, y))
        {
            return Some(Click::View(view));
        }
        if self.row_area(0).contains(x, y) {
            return Some(Click::Desktop);
        }
        if let Some((.., by)) = self.scroll_buttons().find(|(area, ..)| area.contains(x, y)) {
            return Some(Click::Scroll(by));
        }
        self.shown_rows()
            .find(|(area, row)| row.open && area.contains(x, y))
            .map(|(_, row)| Click::Choose(row.window.id))
    }

    /// Follow the pointer, at `at` or outside the viewer, to highlight what
    /// a click would choose. Returns whether that changed.
    pub fn hover(&mut self, at: Option<(usize, usize)>) -> bool {
        let hovered = at
            .and_then(|(x, y)| self.click(x, y))
            .filter(|click| matches!(click, Click::Desktop | Click::Choose(_)));
        std::mem::replace(&mut self.hovered, hovered) != hovered
    }

    /// The windows shown as cards whose pictures the host can send: open
    /// and not minimized. Empty unless the cards are open and the host
    /// offers pictures.
    pub fn wanted_previews(&self) -> Vec<u32> {
        if !self.is_open() || !self.offered() || !self.previews_offered || self.view != View::Cards
        {
            return Vec::new();
        }
        self.shown_rows()
            .filter(|(_, row)| row.open && !row.window.minimized)
            .map(|(_, row)| row.window.id)
            .collect()
    }

    /// Draw the open list in place of the settings, below the tabs.
    pub fn draw_list(&self, canvas: &mut Canvas<'_>, displays: Option<ServedDisplays>) {
        let x = self.row_area(0).x;
        let reason = match self.offer {
            Offer::Offered => None,
            Offer::NotOffered => Some([
                "NOT OFFERED BY THIS HOST",
                "SHOWING ONE APP WINDOW NEEDS AN",
                "UPDATED TOPVNC HOST ON WINDOWS.",
            ]),
            Offer::NeedsPassword => Some([
                "NEEDS A HOST PASSWORD",
                "WINDOW TITLES CAN BE PRIVATE.",
                "SET A PASSWORD ON THE HOST.",
            ]),
        };
        if let Some([what, why, how]) = reason {
            canvas.text(x, ROW_Y, what, TEXT, 2);
            canvas.text(x, ROW_Y + 30, why, MUTED, 2);
            canvas.text(x, ROW_Y + 52, how, MUTED, 2);
            return;
        }
        let buttons = self.view_buttons();
        for (area, view, label) in buttons {
            canvas.button(area, label, view == self.view);
        }
        // The choice is shared, like the display and the served size. The
        // note is smaller where the buttons leave no room for it.
        let note = "ALL VIEWERS SEE YOUR CHOICE";
        let room = buttons[0].0.x.saturating_sub(x + 12);
        let scale = if note.len() * 12 <= room { 2 } else { 1 };
        canvas.text(
            x,
            HEADER_Y + (HEADER_HEIGHT - 7 * scale) / 2,
            &shorten(note, room / (6 * scale)),
            MUTED,
            scale,
        );
        let desktop = match displays {
            Some(ServedDisplays { served: 0, .. }) => "ALL DISPLAYS".into(),
            Some(ServedDisplays { served, count }) => format!("DISPLAY {served} OF {count}"),
            None => String::new(),
        };
        let look = if self.served.is_none() {
            Look::Served
        } else {
            Look::Open
        };
        let note = if self.served.is_none() { "SHOWN" } else { "" };
        draw_row(
            canvas,
            self.row_area(0),
            (look, self.hovered == Some(Click::Desktop)),
            ["FULL DESKTOP", &desktop],
            (note, false),
        );
        if self.rows.is_empty() {
            let area = self.row_area(1);
            canvas.text(area.x, area.y + 21, "NO OPEN WINDOWS YET", MUTED, 2);
        }
        let grid = self.grid();
        for (area, row) in self.shown_rows() {
            let window = &row.window;
            let served = self.served.filter(|served| served.id == window.id);
            let look = if served.is_some() {
                Look::Served
            } else if row.open {
                Look::Open
            } else {
                Look::Closed
            };
            let note = if !row.open {
                ("CLOSED", false)
            } else if window.capture_failed {
                ("CANNOT CAPTURE", true)
            } else if self.requested == Some(window.id) {
                ("OPENING", false)
            } else if window.minimized {
                ("MINIMIZED", false)
            } else if served.is_some_and(|served| served.state == WindowState::Live) {
                ("SHOWN", false)
            } else {
                ("", false)
            };
            let hovered = self.hovered == Some(Click::Choose(window.id));
            let text = [name(window), window.title.as_str()];
            match self.view {
                View::List => draw_row(canvas, area, (look, hovered), text, note),
                View::Cards => draw_card(
                    canvas,
                    area,
                    (look, hovered),
                    (grid.picture, self.preview(window.id)),
                    text,
                    note,
                ),
            }
        }
        if self.scrolls() {
            let footer = self.panel().y + self.panel().h - MARGIN - FOOTER_HEIGHT;
            let label = format!(
                "{}-{} OF {}",
                self.first() + 1,
                (self.first() + self.capacity()).min(self.rows.len()),
                self.rows.len()
            );
            canvas.text(x, footer + 14, &label, MUTED, 2);
            for (area, label, _) in self.scroll_buttons() {
                canvas.button(area, label, false);
            }
        }
    }

    /// What the title says while the chosen window is not live.
    pub fn title_status(&self) -> Option<&'static str> {
        match self.served?.state {
            WindowState::Live => None,
            WindowState::Hidden => Some("app window minimized on the host"),
            WindowState::Closed => Some("app window closed"),
            WindowState::Unavailable => Some("host cannot capture the app window"),
        }
    }

    /// What is written over the picture while the chosen window is not live.
    /// The picture is then old, and the host does not show another one by
    /// itself.
    pub fn notice(&self) -> Option<Notice> {
        let choose_another = "F8 > APPS: CHOOSE ANOTHER WINDOW OR THE DESKTOP";
        match self.served?.state {
            WindowState::Live => None,
            WindowState::Hidden => Some(Notice([
                "THE APP WINDOW IS MINIMIZED ON THE HOST",
                "F8 > APPS: CHOOSE IT AGAIN TO SHOW IT, OR THE DESKTOP",
            ])),
            WindowState::Closed => Some(Notice([
                "THE APP WINDOW WAS CLOSED ON THE HOST",
                choose_another,
            ])),
            WindowState::Unavailable => Some(Notice([
                "THE HOST CANNOT CAPTURE THE APP WINDOW",
                choose_another,
            ])),
        }
    }
}

/// When the pictures of windows were last asked for, so that each is asked
/// for again only every [`PREVIEW_REFRESH`] while it is shown.
#[derive(Debug, Default)]
pub struct PreviewRequests(Vec<(u32, Instant)>);

impl PreviewRequests {
    /// The windows of `wanted` to ask for at `now`. Windows no longer
    /// wanted are forgotten, so they are asked for as soon as they are
    /// shown again.
    pub fn due(&mut self, wanted: &[u32], now: Instant) -> Vec<u32> {
        self.0.retain(|(id, asked)| {
            wanted.contains(id) && now.saturating_duration_since(*asked) < PREVIEW_REFRESH
        });
        let due: Vec<u32> = wanted
            .iter()
            .copied()
            .filter(|id| !self.0.iter().any(|(asked, _)| asked == id))
            .collect();
        self.0.extend(due.iter().map(|id| (*id, now)));
        due
    }
}

/// What to call a window in large type: its app, or its title if the host
/// did not learn the app.
fn name(window: &HostWindow) -> &str {
    if window.app.is_empty() {
        &window.title
    } else {
        &window.app
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Look {
    Open,
    /// What the host serves now.
    Served,
    Closed,
}

/// The square with a name's first letter, as large as fits.
fn draw_letter(canvas: &mut Canvas<'_>, square: Box2, name: &str, (fill, color): (u32, u32)) {
    canvas.fill(square, fill);
    let letter = name.chars().next().map(String::from).unwrap_or_default();
    let scale = (square.w.min(square.h) / 12).max(1);
    canvas.text(
        square.x + square.w.saturating_sub(5 * scale) / 2,
        square.y + square.h.saturating_sub(7 * scale) / 2,
        &letter,
        color,
        scale,
    );
}

/// One choice: a tile with its first letter, its name, a line about it, and
/// on the right a note, which can be an error. The pointer is over it if
/// `hovered`.
fn draw_row(
    canvas: &mut Canvas<'_>,
    area: Box2,
    (look, hovered): (Look, bool),
    [name, detail]: [&str; 2],
    (note, error): (&str, bool),
) {
    let (fill, frame, strong, weak, tile) = match look {
        Look::Open => (PANEL, BORDER, TEXT, MUTED, BORDER),
        Look::Served => (ACCENT, ACCENT, BG, BG, BG),
        Look::Closed => (BG, BORDER, BORDER, BORDER, PANEL),
    };
    let (fill, frame) = if hovered && look == Look::Open {
        (HOVER, ACCENT)
    } else {
        (fill, frame)
    };
    canvas.fill(area, fill);
    canvas.frame(area, frame);
    let inset = (area.h - TILE) / 2;
    let square = Box2 {
        x: area.x + inset,
        y: area.y + inset,
        w: TILE,
        h: TILE,
    };
    let color = if look == Look::Closed { BORDER } else { ACCENT };
    draw_letter(canvas, square, name, (tile, color));

    let left = square.x + TILE + 12;
    let right = area.x + area.w - 12;
    let note_width = note.len() * 12;
    let note_color = if error && look != Look::Served {
        ERROR
    } else {
        weak
    };
    canvas.text(right - note_width, area.y + 11, note, note_color, 2);
    let gap = if note.is_empty() { 0 } else { 12 };
    let name = shorten(name, (right - note_width - gap - left) / 12);
    canvas.text(left, area.y + 11, &name, strong, 2);
    let detail = shorten(detail, (right - left) / 12);
    canvas.text(left, area.y + 32, &detail, weak, 2);
}

/// One choice as a card: a picture of the window, `picture` high, or its
/// first letter while there is none; a note over the picture, which can be
/// an error; and the window's name and title below.
fn draw_card(
    canvas: &mut Canvas<'_>,
    area: Box2,
    (look, hovered): (Look, bool),
    (picture, preview): (usize, Option<&WindowPreview>),
    [name, detail]: [&str; 2],
    (note, error): (&str, bool),
) {
    // What is served is in the accent color, as in the list.
    let (fill, frame, strong, weak) = match look {
        Look::Open if hovered => (HOVER, ACCENT, TEXT, MUTED),
        Look::Open => (PANEL, BORDER, TEXT, MUTED),
        Look::Served => (ACCENT, ACCENT, BG, BG),
        Look::Closed => (BG, BORDER, BORDER, BORDER),
    };
    canvas.fill(area, fill);
    canvas.frame(area, frame);
    let frame = Box2 {
        x: area.x + CARD_PADDING,
        y: area.y + CARD_PADDING,
        w: area.w - 2 * CARD_PADDING,
        h: picture,
    };
    canvas.fill(frame, BG);
    match preview.filter(|_| look != Look::Closed) {
        Some(preview) => {
            let (width, height) = (usize::from(preview.width), usize::from(preview.height));
            // The whole picture, as large as it fits, in the middle.
            let (w, h) = if width * frame.h >= height * frame.w {
                (frame.w, (height * frame.w / width).max(1))
            } else {
                ((width * frame.h / height).max(1), frame.h)
            };
            let shown = Box2 {
                x: frame.x + (frame.w - w) / 2,
                y: frame.y + (frame.h - h) / 2,
                w,
                h,
            };
            canvas.image(shown, (width, height), &preview.pixels);
        }
        None => {
            let side = (frame.h * 3 / 5).min(72);
            let square = Box2 {
                x: frame.x + (frame.w - side) / 2,
                y: frame.y + (frame.h - side) / 2,
                w: side,
                h: side,
            };
            let colors = if look == Look::Closed {
                (PANEL, BORDER)
            } else {
                (PANEL, ACCENT)
            };
            draw_letter(canvas, square, name, colors);
        }
    }
    if !note.is_empty() {
        let note = shorten(note, frame.w.saturating_sub(24) / 12);
        let badge = Box2 {
            x: frame.x + 6,
            y: frame.y + 6,
            w: note.len() * 12 + 12,
            h: 24,
        };
        let (fill, border, color) = match (look, error) {
            (Look::Served, _) => (BG, ACCENT, ACCENT),
            (_, true) => (BG, ERROR, ERROR),
            _ => (BG, BORDER, MUTED),
        };
        canvas.fill(badge, fill);
        canvas.frame(badge, border);
        canvas.text(badge.x + 6, badge.y + 5, &note, color, 2);
    }
    let limit = (area.w - 2 * CARD_PADDING) / 12;
    let text_y = frame.y + frame.h + 8;
    canvas.text(frame.x, text_y, &shorten(name, limit), strong, 2);
    canvas.text(frame.x, text_y + 20, &shorten(detail, limit), weak, 2);
}

/// Cut `text` to `limit` characters, marking the cut.
fn shorten(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut short: String = text.chars().take(limit.saturating_sub(3)).collect();
    short.push_str("...");
    short
}

/// Two lines over the middle of the picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Notice([&'static str; 2]);

impl Notice {
    /// Where it is in a window of this size, and the size of each line's
    /// letters, which shrink in a narrow window, the second line's first.
    fn layout(self, (width, height): (usize, usize)) -> (Box2, [usize; 2]) {
        let needed = |scales: [usize; 2]| {
            let [first, second] = [0, 1].map(|line| self.0[line].len() * 6 * scales[line]);
            first.max(second) + 32
        };
        let scales = [[2, 2], [2, 1]]
            .into_iter()
            .find(|scales| needed(*scales) <= width)
            .unwrap_or([1, 1]);
        let (w, h) = (needed(scales), 7 * (scales[0] + scales[1]) + 42);
        let area = Box2 {
            x: width.saturating_sub(w) / 2,
            y: height.saturating_sub(h) / 2,
            w,
            h,
        };
        (area, scales)
    }

    pub fn area(self, size: (usize, usize)) -> Box2 {
        self.layout(size).0
    }

    pub fn draw(self, canvas: &mut Canvas<'_>, size: (usize, usize)) {
        let (area, scales) = self.layout(size);
        canvas.fill(area, BG);
        canvas.frame(area, ERROR);
        let mut y = area.y + 16;
        for ((line, scale), color) in self.0.into_iter().zip(scales).zip([TEXT, MUTED]) {
            let x = area.x + area.w.saturating_sub(line.len() * 6 * scale) / 2;
            canvas.text(x, y, line, color, scale);
            y += 7 * scale + 10;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: u32) -> HostWindow {
        HostWindow {
            id,
            app: format!("app{id}"),
            title: format!("Title {id}"),
            minimized: false,
            capture_failed: false,
        }
    }

    fn live(id: u32) -> Option<ServedWindow> {
        Some(ServedWindow {
            id,
            state: WindowState::Live,
        })
    }

    /// A picker in a viewer that lists eight windows at once.
    fn picker(windows: &[HostWindow]) -> WindowPicker {
        let mut picker = WindowPicker::default();
        picker.set_view(View::List);
        picker.resize((1280, 720));
        assert!(picker.update(Offer::Offered, None, windows.into()));
        picker.open();
        picker
    }

    /// A picker in a viewer that shows two rows of four cards at once.
    fn cards(windows: &[HostWindow]) -> WindowPicker {
        let mut picker = WindowPicker::default();
        assert_eq!(picker.view, View::Cards);
        picker.resize((1280, 720));
        assert!(picker.update(Offer::Offered, None, windows.into()));
        picker.open();
        picker
    }

    /// A picture of `width` by `height` pixels in one color.
    fn picture(width: u16, height: u16, color: u32) -> Arc<WindowPreview> {
        Arc::new(WindowPreview {
            width,
            height,
            pixels: vec![color; usize::from(width) * usize::from(height)],
        })
    }

    /// Click the window at `index`, below the desktop.
    fn click_row(picker: &WindowPicker, index: usize) -> Option<Click> {
        let area = picker.row_area(index + 1);
        picker.click(area.x + 5, area.y + 5)
    }

    fn click_button(picker: &WindowPicker, label: &str) -> Option<Click> {
        let (area, ..) = picker
            .scroll_buttons()
            .find(|(_, shown, _)| *shown == label)?;
        picker.click(area.x, area.y)
    }

    #[test]
    fn clicks_choose_the_window_drawn_there() {
        let windows: Vec<_> = (1..=30).map(window).collect();
        let mut picker = picker(&windows);
        assert_eq!(picker.capacity(), 8);
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(1)));
        assert_eq!(click_row(&picker, 7), Some(Click::Choose(8)));
        // Between two rows, and below the last.
        let area = picker.row_area(1);
        assert_eq!(picker.click(area.x + 5, area.y + area.h + 1), None);
        assert_eq!(click_row(&picker, 8), None);
        assert_eq!(click_button(&picker, "PREV"), None);
        assert_eq!(click_button(&picker, "NEXT"), Some(Click::Scroll(8)));
        picker.scroll(8);
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(9)));
        // The wheel moves by single windows.
        picker.wheel(1);
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(10)));
        // The last windows fill the list.
        picker.scroll(99);
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(23)));
        assert_eq!(click_row(&picker, 7), Some(Click::Choose(30)));
        assert_eq!(click_button(&picker, "NEXT"), None);
        assert_eq!(click_button(&picker, "PREV"), Some(Click::Scroll(-8)));
        // One step back moves at once, however far it was scrolled past.
        picker.scroll(-1);
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(22)));
        // The desktop stays on top.
        let desktop = picker.row_area(0);
        assert_eq!(picker.click(desktop.x, desktop.y), Some(Click::Desktop));
        picker.scroll(-99);
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(1)));
        picker.close();
        assert!(!picker.is_open());
        assert_eq!(click_row(&picker, 0), None);
    }

    #[test]
    fn the_list_adapts_to_the_viewer() {
        let windows: Vec<_> = (1..=30).map(window).collect();
        let mut picker = picker(&windows);
        for size in [(1280, 720), (800, 500), (3840, 2160), (448, 400)] {
            picker.resize(size);
            let panel = picker.panel();
            assert!(panel.x + panel.w <= size.0, "{size:?}");
            assert!(panel.y + panel.h <= size.1, "{size:?}");
            let last = picker.row_area(picker.capacity());
            let (next, ..) = picker.scroll_buttons().last().unwrap();
            assert!(last.y + last.h < next.y);
            assert!(next.y + next.h < panel.y + panel.h);
        }
        // Scrolled to the end, a viewer that grows shows more windows.
        picker.resize((800, 500));
        picker.scroll(99);
        picker.resize((1280, 1080));
        assert_eq!(click_row(&picker, 11), Some(Click::Choose(30)));
        // A short list takes only the room it needs.
        let tall = picker.panel().h;
        picker.update(Offer::Offered, None, [window(1)].into());
        picker.open();
        assert!(picker.panel().h < tall / 3);
        picker.close();
        assert_eq!(picker.panel().w, SETTINGS_PANEL.w);
    }

    #[test]
    fn clicks_choose_the_card_drawn_there() {
        let windows: Vec<_> = (1..=30).map(window).collect();
        let mut picker = cards(&windows);
        let grid = picker.grid();
        assert_eq!((grid.columns, grid.rows), (4, 2));
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(1)));
        assert_eq!(click_row(&picker, 3), Some(Click::Choose(4)));
        assert_eq!(click_row(&picker, 4), Some(Click::Choose(5)));
        assert_eq!(click_row(&picker, 7), Some(Click::Choose(8)));
        // Between two cards, and below the last row.
        let area = picker.row_area(1);
        assert_eq!(picker.click(area.x + area.w + 1, area.y + 5), None);
        assert_eq!(picker.click(area.x + 5, area.y + area.h + 1), None);
        assert_eq!(click_row(&picker, 8), None);
        // The wheel moves by rows, and the buttons by pages.
        picker.wheel(1);
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(5)));
        assert_eq!(click_button(&picker, "NEXT"), Some(Click::Scroll(8)));
        picker.scroll(8);
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(13)));
        // The last row may have fewer cards; rows start at a multiple of
        // the columns.
        picker.scroll(99);
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(25)));
        assert_eq!(click_row(&picker, 5), Some(Click::Choose(30)));
        assert_eq!(click_row(&picker, 6), None);
        assert_eq!(click_button(&picker, "NEXT"), None);
        picker.scroll(-1);
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(21)));
        picker.wheel(-99);
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(1)));
        // The desktop stays on top.
        let desktop = picker.row_area(0);
        assert_eq!(picker.click(desktop.x, desktop.y), Some(Click::Desktop));
    }

    #[test]
    fn the_view_buttons_switch_between_list_and_cards() {
        let windows: Vec<_> = (1..=30).map(window).collect();
        let mut picker = cards(&windows);
        let [(list, ..), (cards, ..)] = picker.view_buttons();
        assert_eq!(picker.click(list.x, list.y), Some(Click::View(View::List)));
        assert_eq!(
            picker.click(cards.x, cards.y),
            Some(Click::View(View::Cards))
        );
        // The buttons are below the tabs and above the desktop.
        for area in [list, cards] {
            assert!(area.y >= 52 && area.y + area.h < picker.row_area(0).y);
        }
        assert!(picker.panel().w > MAX_WIDTH);
        picker.scroll(8);
        picker.set_view(View::List);
        // From the first window, in a narrower panel.
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(1)));
        assert_eq!(picker.panel().w, MAX_WIDTH);
        let [_, (cards, ..)] = picker.view_buttons();
        assert!(cards.x + cards.w <= picker.panel().x + picker.panel().w);
        // A host without windows has no views to choose.
        picker.update(Offer::NotOffered, None, Arc::default());
        assert_eq!(picker.click(cards.x, cards.y), None);
        for view in [View::List, View::Cards] {
            assert_eq!(View::from_name(view.name()), Some(view));
        }
        assert_eq!(View::from_name("grid"), None);
    }

    #[test]
    fn cards_adapt_to_the_viewer() {
        let windows: Vec<_> = (1..=64).map(window).collect();
        let mut picker = cards(&windows);
        for size in [
            (1280, 720),
            (800, 500),
            (3840, 2160),
            (1920, 1080),
            (448, 400),
            (600, 900),
        ] {
            picker.resize(size);
            let panel = picker.panel();
            assert!(panel.x + panel.w <= size.0, "{size:?}");
            assert!(panel.y + panel.h <= size.1, "{size:?}");
            let grid = picker.grid();
            assert!(grid.rows <= MAX_CARD_ROWS && grid.width >= CARD_MIN_WIDTH);
            assert!(grid.picture >= CARD_MIN_PICTURE_HEIGHT, "{size:?}");
            let last = picker.row_area(grid.capacity());
            assert!(last.x + last.w <= panel.x + panel.w - MARGIN, "{size:?}");
            let (next, ..) = picker.scroll_buttons().last().unwrap();
            assert!(last.y + last.h < next.y, "{size:?}");
            assert!(next.y + next.h < panel.y + panel.h);
            // Cards fill the width.
            let first = picker.row_area(1);
            assert!(
                panel.x + panel.w - MARGIN - (last.x + last.w) < grid.columns,
                "{size:?}"
            );
            assert_eq!(first.x, panel.x + MARGIN);
        }
        // A short list takes only the room it needs.
        picker.resize((1920, 1080));
        let tall = picker.panel().h;
        picker.update(Offer::Offered, None, [window(1)].into());
        picker.open();
        assert!(picker.panel().h < tall / 2);
    }

    #[test]
    fn pictures_are_asked_for_the_cards_shown() {
        let mut windows: Vec<_> = (1..=30).map(window).collect();
        windows[1].minimized = true;
        let mut picker = cards(&windows);
        // Hosts that do not offer pictures are not asked.
        assert!(picker.wanted_previews().is_empty());
        assert!(picker.set_previews(true, Vec::new()));
        assert!(!picker.set_previews(true, Vec::new()));
        assert_eq!(picker.wanted_previews(), [1, 3, 4, 5, 6, 7, 8]);
        picker.scroll(8);
        assert_eq!(picker.wanted_previews(), (9..=16).collect::<Vec<_>>());
        // A closed window is not asked for.
        picker.update(Offer::Offered, None, windows[..9].into());
        assert_eq!(picker.wanted_previews(), [9]);
        picker.set_view(View::List);
        assert!(picker.wanted_previews().is_empty());
        picker.set_view(View::Cards);
        picker.close();
        assert!(picker.wanted_previews().is_empty());

        let mut requests = PreviewRequests::default();
        let start = Instant::now();
        assert_eq!(requests.due(&[1, 2], start), [1, 2]);
        assert!(
            requests
                .due(&[1, 2], start + PREVIEW_REFRESH / 2)
                .is_empty()
        );
        assert_eq!(requests.due(&[2, 3], start + PREVIEW_REFRESH / 2), [3]);
        // Shown again: asked for again.
        assert_eq!(requests.due(&[1, 2, 3], start + PREVIEW_REFRESH / 2), [1]);
        assert_eq!(requests.due(&[1, 2, 3], start + PREVIEW_REFRESH), [2]);
    }

    #[test]
    fn the_pointer_highlights_what_a_click_would_choose() {
        let windows: Vec<_> = (1..=3).map(window).collect();
        let mut picker = cards(&windows);
        let area = picker.row_area(2);
        let blank = draw(&picker, None);
        assert!(picker.hover(Some((area.x + 5, area.y + 5))));
        assert!(!picker.hover(Some((area.x + 6, area.y + 6))));
        assert!(draw(&picker, None) != blank);
        let desktop = picker.row_area(0);
        assert!(picker.hover(Some((desktop.x + 5, desktop.y + 5))));
        // Buttons and empty room highlight nothing.
        let [(list, ..), _] = picker.view_buttons();
        assert!(picker.hover(Some((list.x, list.y))));
        assert!(!picker.hover(Some((0, 0))));
        assert_eq!(draw(&picker, None), blank);
        assert!(!picker.hover(None));
    }

    #[test]
    fn cards_show_pictures_where_the_host_sent_them() {
        let mut windows: Vec<_> = (1..=4).map(window).collect();
        windows[3].capture_failed = true;
        let mut picker = cards(&windows);
        picker.update(Offer::Offered, live(2), windows.as_slice().into());
        let without = draw(&picker, None);
        const RED: u32 = 0x00ff_0000;
        let previews = vec![
            (1, picture(320, 180, RED)),
            // Tall, small, and empty pictures.
            (2, picture(90, 240, RED)),
            (3, picture(3, 2, RED)),
            (4, Arc::new(WindowPreview::default())),
        ];
        assert!(picker.set_previews(true, previews));
        let with = draw(&picker, None);
        let reds = |pixels: &[u32]| pixels.iter().filter(|pixel| **pixel == RED).count();
        assert_eq!(reds(&without), 0);
        let grid = picker.grid();
        // Each picture fills its frame's width or height.
        let frame = (grid.width - 2 * CARD_PADDING, grid.picture);
        let wide = frame.0 * (frame.0 * 180 / 320);
        let tall = grid.picture * (90 * grid.picture / 240);
        let small = frame.0.min(frame.1 * 3 / 2) * frame.1.min(frame.0 * 2 / 3);
        let count = reds(&with);
        assert!(count >= wide + tall + small - 3 * frame.0, "{count}");
        assert!(count <= wide + tall + small + 3 * frame.0, "{count}");
        // A closed window shows no picture.
        picker.update(Offer::Offered, live(2), windows[1..].into());
        assert!(reds(&draw(&picker, None)) < count);
    }

    #[test]
    fn a_host_without_windows_has_nothing_to_click() {
        for offer in [Offer::NotOffered, Offer::NeedsPassword] {
            let mut picker = WindowPicker::default();
            picker.update(offer, None, Arc::default());
            picker.open();
            let panel = picker.panel();
            for y in (panel.y..panel.y + panel.h).step_by(5) {
                assert_eq!(picker.click(panel.x + panel.w / 2, y), None);
            }
            // The reason fits the narrowest panel.
            let blank = draw(&WindowPicker::default(), None);
            assert!(draw(&picker, None) != blank);
        }
    }

    /// The list drawn on a canvas a little wider than its panel, whose
    /// pixels right of and below the rows must stay as they were.
    fn draw(picker: &WindowPicker, displays: Option<ServedDisplays>) -> Vec<u32> {
        let panel = picker.panel();
        let (width, height) = (panel.x + panel.w + 40, panel.y + panel.h + 40);
        let mut pixels = vec![0x123456; width * height];
        picker.draw_list(&mut Canvas::new(&mut pixels, width, height), displays);
        for (at, pixel) in pixels.iter().enumerate() {
            let (x, y) = (at % width, at / width);
            assert!(
                *pixel == 0x123456
                    || (x < panel.x + panel.w - MARGIN && y < panel.y + panel.h - MARGIN),
                "drawn at {x}, {y}"
            );
        }
        pixels
    }

    #[test]
    fn a_new_list_does_not_move_rows_under_the_pointer() {
        let mut picker = picker(&[window(1), window(2), window(3)]);
        // Window 2 closed, 3 came to the front, and 4 is new.
        let latest: Arc<[HostWindow]> = [window(4), window(3), window(1)].into();
        assert!(picker.update(Offer::Offered, None, Arc::clone(&latest)));
        assert!(!picker.update(Offer::Offered, None, Arc::clone(&latest)));
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(1)));
        assert_eq!(click_row(&picker, 1), None);
        assert_eq!(click_row(&picker, 2), Some(Click::Choose(3)));
        assert_eq!(click_row(&picker, 3), Some(Click::Choose(4)));
        // Opened again, the list has the host's order.
        picker.open();
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(4)));
        assert_eq!(click_row(&picker, 3), None);
    }

    #[test]
    fn the_list_closes_once_the_chosen_window_is_served() {
        let windows: Arc<[HostWindow]> = [window(1), window(2)].into();
        let mut picker = picker(&windows);
        picker.requested(2);
        // Another viewer's choice is not this one's.
        picker.update(Offer::Offered, live(1), Arc::clone(&windows));
        assert!(picker.is_open());
        picker.update(Offer::Offered, live(2), Arc::clone(&windows));
        assert!(!picker.is_open());
        assert_eq!(picker.served(), live(2));
        // Choosing it again has nothing to wait for.
        picker.open();
        picker.requested(2);
        assert!(!picker.is_open());
        // A refused choice leaves the list open.
        picker.open();
        picker.requested(1);
        let refused = HostWindow {
            capture_failed: true,
            ..window(1)
        };
        picker.update(Offer::Offered, live(2), [refused, window(2)].into());
        assert!(picker.is_open());
        assert_eq!(picker.requested, None);
    }

    #[test]
    fn viewers_are_told_why_the_window_is_not_live() {
        let mut picker = WindowPicker::default();
        assert_eq!((picker.title_status(), picker.notice()), (None, None));
        picker.update(Offer::Offered, live(1), Arc::default());
        assert_eq!((picker.title_status(), picker.notice()), (None, None));
        let mut seen = Vec::new();
        for state in [
            WindowState::Hidden,
            WindowState::Closed,
            WindowState::Unavailable,
        ] {
            picker.update(
                Offer::Offered,
                Some(ServedWindow { id: 1, state }),
                Arc::default(),
            );
            let notice = picker.notice().unwrap();
            assert!(!seen.contains(&notice));
            seen.push(notice);
            assert!(picker.title_status().is_some());
            // Inside the window, centered, whatever its size.
            for size in [(1920, 1080), (500, 400), (320, 200), (1, 1)] {
                let area = notice.area(size);
                if area.w <= size.0 {
                    assert!(area.x + area.w <= size.0);
                }
                let mut pixels = vec![0; size.0 * size.1];
                notice.draw(&mut Canvas::new(&mut pixels, size.0, size.1), size);
            }
        }
    }

    /// Every label stays inside its box, for names of any length.
    #[test]
    fn the_list_fits_the_panel() {
        let long = HostWindow {
            id: 1,
            app: "W".repeat(64),
            title: "ไทย ".repeat(50),
            minimized: true,
            capture_failed: true,
        };
        let windows: Vec<_> = (1..=64)
            .map(|id| HostWindow { id, ..long.clone() })
            .collect();
        let mut picker = picker(&windows);
        let displays = Some(ServedDisplays {
            served: 1,
            count: topvnc::MAX_SERVED_DISPLAYS,
        });
        picker.set_previews(
            true,
            (1..=64)
                .map(|id| (id, picture(320, 240, 0x00ab_cdef)))
                .collect(),
        );
        for view in [View::List, View::Cards] {
            picker.set_view(view);
            for size in [(1280, 720), (448, 400), (1920, 1080), (1, 1)] {
                picker.resize(size);
                for _ in 0..4 {
                    draw(&picker, displays);
                    picker.scroll(20);
                }
                picker.scroll(-99);
            }
        }
        assert_eq!(shorten("abcdef", 6), "abcdef");
        assert_eq!(shorten("abcdefg", 6), "abc...");
        assert_eq!(shorten("กขคงจฉช", 5), "กข...");
        assert_eq!(shorten("abcd", 1), "...");
    }
}
