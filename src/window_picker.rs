//! The APPS tab of the F8 panel, where one of the host's app windows is
//! chosen, and what the viewer says while the chosen one is not live. See
//! `specs/026-window-streaming/spec.md`.

use crate::ui::{ACCENT, BG, BORDER, Box2, Canvas, ERROR, MUTED, PANEL, SETTINGS_PANEL, TEXT};
use std::sync::Arc;
use topvnc::{HostWindow, ServedDisplays, ServedWindow, WindowState};

/// The first row, which is the desktop. The windows follow below.
const ROW_Y: usize = 90;
const ROW_HEIGHT: usize = 56;
const ROW_STEP: usize = 62;
/// Between the panel's frame and its rows.
const MARGIN: usize = 16;
/// Titles are long: the panel is as wide as the viewer allows, up to this.
const MAX_WIDTH: usize = 720;
/// The most windows shown without scrolling, in a viewer tall enough.
const MAX_SHOWN: usize = 12;
/// The PREV and NEXT buttons, which are there only if the list scrolls.
const FOOTER_HEIGHT: usize = 42;
const FOOTER_BUTTON_WIDTH: usize = 72;
/// The square with an app's first letter.
const TILE: usize = 36;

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
}

/// What a click in the open list does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    /// Move the list by this many windows; see [`WindowPicker::scroll`].
    Scroll(isize),
    /// Go back from a window to the display served before it.
    Desktop,
    Choose(u32),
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
        self.rows = Arc::default();
        self.merge();
    }

    pub fn close(&mut self) {
        self.first = None;
        self.requested = None;
    }

    /// Lay the list out for a viewer of this size, in logical pixels.
    pub fn resize(&mut self, size: (usize, usize)) {
        self.size = size;
    }

    /// How many windows are shown at once, if there are enough.
    fn capacity(&self) -> usize {
        let used = ROW_Y + ROW_STEP + FOOTER_HEIGHT + MARGIN + SETTINGS_PANEL.y;
        (self.size.1.saturating_sub(used) / ROW_STEP).clamp(2, MAX_SHOWN)
    }

    fn scrolls(&self) -> bool {
        self.rows.len() > self.capacity()
    }

    /// The first window shown. It depends on the viewer's size, so that a
    /// larger viewer does not leave room unused below the last one.
    fn first(&self) -> usize {
        let last = self.rows.len().saturating_sub(self.capacity());
        self.first.unwrap_or(0).min(last)
    }

    /// Move the list by this many windows, or back if negative.
    pub fn scroll(&mut self, by: isize) {
        if self.is_open() {
            self.first = Some(self.first().saturating_add_signed(by));
            self.first = Some(self.first());
        }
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
        let rows = 1 + self.rows.len().clamp(1, self.capacity());
        // The gap below the last row separates it from the footer.
        let content = if self.scrolls() {
            rows * ROW_STEP + FOOTER_HEIGHT
        } else {
            (rows - 1) * ROW_STEP + ROW_HEIGHT
        };
        let bottom = ROW_Y + content + MARGIN;
        Box2 {
            w: self
                .size
                .0
                .saturating_sub(2 * SETTINGS_PANEL.x)
                .clamp(SETTINGS_PANEL.w, MAX_WIDTH),
            h: bottom - SETTINGS_PANEL.y,
            ..SETTINGS_PANEL
        }
    }

    /// Row 0 is the desktop, and the windows shown follow.
    fn row_area(&self, index: usize) -> Box2 {
        let panel = self.panel();
        Box2 {
            x: panel.x + MARGIN,
            y: ROW_Y + index * ROW_STEP,
            w: panel.w - 2 * MARGIN,
            h: ROW_HEIGHT,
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
        // The choice is shared, like the display and the served size.
        canvas.text(x, 64, "ALL VIEWERS SEE YOUR CHOICE", MUTED, 2);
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
            look,
            ["FULL DESKTOP", &desktop],
            (note, false),
        );
        if self.rows.is_empty() {
            let area = self.row_area(1);
            canvas.text(area.x, area.y + 21, "NO OPEN WINDOWS YET", MUTED, 2);
        }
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
            draw_row(canvas, area, look, [name(window), &window.title], note);
        }
        if self.scrolls() {
            let footer = self.panel().y + self.panel().h - MARGIN - FOOTER_HEIGHT;
            let label = format!(
                "{}-{} OF {}",
                self.first() + 1,
                self.first() + self.capacity(),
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

/// One choice: a tile with its first letter, its name, a line about it, and
/// on the right a note, which can be an error.
fn draw_row(
    canvas: &mut Canvas<'_>,
    area: Box2,
    look: Look,
    [name, detail]: [&str; 2],
    (note, error): (&str, bool),
) {
    let (fill, frame, strong, weak, tile) = match look {
        Look::Open => (PANEL, BORDER, TEXT, MUTED, BORDER),
        Look::Served => (ACCENT, ACCENT, BG, BG, BG),
        Look::Closed => (BG, BORDER, BORDER, BORDER, PANEL),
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
    canvas.fill(square, tile);
    let letter = name.chars().next().map(String::from).unwrap_or_default();
    let color = if look == Look::Closed { BORDER } else { ACCENT };
    canvas.text(square.x + 11, square.y + 8, &letter, color, 3);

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

    /// A picker in a viewer that shows eight windows at once.
    fn picker(windows: &[HostWindow]) -> WindowPicker {
        let mut picker = WindowPicker::default();
        picker.resize((1280, 720));
        assert!(picker.update(Offer::Offered, None, windows.into()));
        picker.open();
        picker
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
        picker.scroll(1);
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
        for size in [(1280, 720), (448, 400), (1, 1)] {
            picker.resize(size);
            for _ in 0..4 {
                draw(&picker, displays);
                picker.scroll(20);
            }
            picker.scroll(-99);
        }
        assert_eq!(shorten("abcdef", 6), "abcdef");
        assert_eq!(shorten("abcdefg", 6), "abc...");
        assert_eq!(shorten("กขคงจฉช", 5), "กข...");
        assert_eq!(shorten("abcd", 1), "...");
    }
}
