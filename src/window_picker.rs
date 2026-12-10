//! Choosing one of the host's app windows in the F8 panel, and what the
//! viewer says while the chosen one is not live. See
//! `specs/026-window-streaming/spec.md`.

use crate::ui::{ACCENT, BG, BORDER, Box2, CLOSE_SETTINGS, Canvas, ERROR, MUTED, PANEL, TEXT};
use std::sync::Arc;
use topvnc::{HostWindow, ServedWindow, WindowState};

/// The panel's button for the app window, below the display buttons.
pub const LIVE_WINDOW: Box2 = Box2 {
    x: 118,
    y: 153,
    w: 298,
    h: 22,
};
pub const ROWS_PER_PAGE: usize = 12;
const ROW: Box2 = Box2 {
    x: 24,
    y: 66,
    w: 392,
    h: 44,
};
const ROW_STEP: usize = 48;
const BACK: Box2 = Box2 {
    x: 24,
    y: 656,
    w: 110,
    h: 42,
};
const PREVIOUS: Box2 = Box2 {
    x: 226,
    y: 656,
    w: 92,
    h: 42,
};
const NEXT: Box2 = Box2 {
    x: 324,
    y: 656,
    w: 92,
    h: 42,
};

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
    /// The page shown, while the list is open.
    page: Option<usize>,
    /// The window asked for, until the host serves or refuses it.
    requested: Option<u32>,
}

/// What a click in the open list does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    Back,
    Previous,
    Next,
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
                // The choice worked; go back to the settings.
                self.requested = None;
                self.page = None;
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
        if let Some(page) = &mut self.page {
            *page = (*page).min(self.rows.len().saturating_sub(1) / ROWS_PER_PAGE);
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
        self.page.is_some()
    }

    /// Open the list in the host's present order, frontmost first. The
    /// caller asks the host for a new list.
    pub fn open(&mut self) {
        self.page = Some(0);
        self.requested = None;
        self.rows = Arc::default();
        self.merge();
    }

    pub fn close(&mut self) {
        self.page = None;
        self.requested = None;
    }

    fn pages(&self) -> usize {
        self.rows.len().div_ceil(ROWS_PER_PAGE).max(1)
    }

    /// Turn `pages` pages forward, or back if negative.
    pub fn turn(&mut self, pages: isize) {
        let last = self.pages() - 1;
        if let Some(page) = &mut self.page {
            *page = page.saturating_add_signed(pages).min(last);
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

    fn shown_rows(&self) -> impl Iterator<Item = (Box2, &Row)> {
        let first = self.page.unwrap_or(0) * ROWS_PER_PAGE;
        self.rows
            .iter()
            .skip(first)
            .take(ROWS_PER_PAGE)
            .enumerate()
            .map(|(index, row)| {
                let area = Box2 {
                    y: ROW.y + index * ROW_STEP,
                    ..ROW
                };
                (area, row)
            })
    }

    /// What a click at (`x`, `y`) in the open list does.
    pub fn click(&self, x: usize, y: usize) -> Option<Click> {
        let page = self.page?;
        if BACK.contains(x, y) {
            Some(Click::Back)
        } else if PREVIOUS.contains(x, y) && page > 0 {
            Some(Click::Previous)
        } else if NEXT.contains(x, y) && page + 1 < self.pages() {
            Some(Click::Next)
        } else {
            self.shown_rows()
                .find(|(area, row)| row.open && area.contains(x, y))
                .map(|(_, row)| Click::Choose(row.window.id))
        }
    }

    /// Draw the settings panel's APP row.
    pub fn draw_button(&self, canvas: &mut Canvas<'_>) {
        canvas.text(24, LIVE_WINDOW.y + 4, "APP", ACCENT, 2);
        let reason = match self.offer {
            Offer::Offered => {
                let label = match self.served {
                    None => "CHOOSE WINDOW".into(),
                    Some(served) => self
                        .latest
                        .iter()
                        .chain(self.rows.iter().map(|row| &row.window))
                        .find(|window| window.id == served.id)
                        .map_or_else(|| "ONE APP WINDOW".into(), name),
                };
                let label = shorten(&label, (LIVE_WINDOW.w - 24) / 12);
                canvas.button(LIVE_WINDOW, &label, self.served.is_some());
                return;
            }
            Offer::NotOffered => "NOT OFFERED BY THIS HOST",
            Offer::NeedsPassword => "NEEDS A HOST PASSWORD",
        };
        canvas.text(LIVE_WINDOW.x, LIVE_WINDOW.y + 8, reason, MUTED, 1);
    }

    /// Draw the open list in place of the settings.
    pub fn draw_list(&self, canvas: &mut Canvas<'_>) {
        canvas.text(24, 28, "CHOOSE A WINDOW", TEXT, 3);
        canvas.button(CLOSE_SETTINGS, "CLOSE", false);
        canvas.text(
            24,
            54,
            "EVERY VIEWER OF THIS HOST WILL SEE ONLY THAT WINDOW",
            MUTED,
            1,
        );
        if self.rows.is_empty() {
            canvas.text(ROW.x, ROW.y + 16, "NO OPEN WINDOWS YET", MUTED, 2);
        }
        for (area, row) in self.shown_rows() {
            let window = &row.window;
            let served = self.served.is_some_and(|served| served.id == window.id);
            let (fill, frame, strong, weak) = if served {
                (ACCENT, ACCENT, BG, BG)
            } else if row.open {
                (PANEL, BORDER, TEXT, MUTED)
            } else {
                (BG, BORDER, BORDER, BORDER)
            };
            canvas.fill(area, fill);
            canvas.frame(area, frame);
            let (note, color) = if !row.open {
                ("CLOSED", weak)
            } else if self.requested == Some(window.id) && !window.capture_failed {
                ("OPENING", strong)
            } else if window.capture_failed {
                ("CANNOT BE CAPTURED", if served { BG } else { ERROR })
            } else if window.minimized {
                ("MINIMIZED", weak)
            } else {
                ("", weak)
            };
            let note_width = note.len() * 6;
            let right = area.x + area.w - 10;
            canvas.text(right - note_width, area.y + 9, note, color, 1);
            let name_chars = (right - note_width - area.x - 20) / 12;
            let app = shorten(&name(window), name_chars);
            canvas.text(area.x + 10, area.y + 7, &app, strong, 2);
            let title = shorten(&window.title, (area.w - 20) / 6);
            canvas.text(area.x + 10, area.y + 29, &title, weak, 1);
        }
        canvas.button(BACK, "BACK", false);
        if self.pages() > 1 {
            let page = self.page.unwrap_or(0);
            let label = format!("{} / {}", page + 1, self.pages());
            canvas.text(150, BACK.y + 17, &label, MUTED, 1);
            for (area, label, enabled) in [
                (PREVIOUS, "PREV", page > 0),
                (NEXT, "NEXT", page + 1 < self.pages()),
            ] {
                if enabled {
                    canvas.button(area, label, false);
                }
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
        let choose_another = "F8: CHOOSE ANOTHER WINDOW OR A DISPLAY";
        match self.served?.state {
            WindowState::Live => None,
            WindowState::Hidden => Some(Notice([
                "THE APP WINDOW IS MINIMIZED ON THE HOST",
                "F8: CHOOSE IT AGAIN TO SHOW IT, OR CHOOSE A DISPLAY",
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
fn name(window: &HostWindow) -> String {
    if window.app.is_empty() {
        window.title.clone()
    } else {
        window.app.clone()
    }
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
    /// Where it is in a window of this size, and the size of its first
    /// line's letters, which shrink in a narrow window.
    fn layout(self, (width, height): (usize, usize)) -> (Box2, usize) {
        let needed = |scale: usize| {
            let first = self.0[0].len() * 6 * scale;
            first.max(self.0[1].len() * 6) + 32
        };
        let scale = if needed(2) <= width { 2 } else { 1 };
        let (w, h) = (needed(scale), 7 * scale + 49);
        let area = Box2 {
            x: width.saturating_sub(w) / 2,
            y: height.saturating_sub(h) / 2,
            w,
            h,
        };
        (area, scale)
    }

    pub fn area(self, size: (usize, usize)) -> Box2 {
        self.layout(size).0
    }

    pub fn draw(self, canvas: &mut Canvas<'_>, size: (usize, usize)) {
        let (area, scale) = self.layout(size);
        canvas.fill(area, BG);
        canvas.frame(area, ERROR);
        let centered =
            |text: &str, scale: usize| area.x + area.w.saturating_sub(text.len() * 6 * scale) / 2;
        canvas.text(
            centered(self.0[0], scale),
            area.y + 16,
            self.0[0],
            TEXT,
            scale,
        );
        let second = area.y + 16 + 7 * scale + 10;
        canvas.text(centered(self.0[1], 1), second, self.0[1], MUTED, 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::SETTINGS_PANEL;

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

    fn picker(windows: &[HostWindow]) -> WindowPicker {
        let mut picker = WindowPicker::default();
        assert!(picker.update(Offer::Offered, None, windows.into()));
        picker.open();
        picker
    }

    fn row(index: usize) -> (usize, usize) {
        (ROW.x + 5, ROW.y + index * ROW_STEP + 5)
    }

    fn click_row(picker: &WindowPicker, index: usize) -> Option<Click> {
        let (x, y) = row(index);
        picker.click(x, y)
    }

    #[test]
    fn clicks_choose_the_window_drawn_there() {
        let windows: Vec<_> = (1..=30).map(window).collect();
        let mut picker = picker(&windows);
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(1)));
        assert_eq!(click_row(&picker, 11), Some(Click::Choose(12)));
        // Between two rows, and below the last.
        assert_eq!(picker.click(ROW.x + 5, ROW.y + ROW.h + 1), None);
        assert_eq!(click_row(&picker, 12), None);
        assert_eq!(picker.click(PREVIOUS.x, PREVIOUS.y), None);
        assert_eq!(picker.click(NEXT.x, NEXT.y), Some(Click::Next));
        picker.turn(1);
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(13)));
        picker.turn(5);
        assert_eq!(click_row(&picker, 5), Some(Click::Choose(30)));
        assert_eq!(click_row(&picker, 6), None);
        assert_eq!(picker.click(NEXT.x, NEXT.y), None);
        assert_eq!(picker.click(PREVIOUS.x, PREVIOUS.y), Some(Click::Previous));
        picker.turn(-9);
        assert_eq!(click_row(&picker, 0), Some(Click::Choose(1)));
        assert_eq!(picker.click(BACK.x, BACK.y), Some(Click::Back));
        picker.close();
        assert!(!picker.is_open());
        assert_eq!(click_row(&picker, 0), None);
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
        let size = (
            SETTINGS_PANEL.x + SETTINGS_PANEL.w,
            SETTINGS_PANEL.y + SETTINGS_PANEL.h,
        );
        for _ in 0..picker.pages() {
            let mut pixels = vec![PANEL; size.0 * size.1];
            picker.draw_list(&mut Canvas::new(&mut pixels, size.0, size.1));
            picker.draw_button(&mut Canvas::new(&mut pixels, size.0, size.1));
            for y in 0..size.1 {
                // Nothing is drawn right of the rows.
                let right = y * size.0 + CLOSE_SETTINGS.x + CLOSE_SETTINGS.w;
                assert!(
                    pixels[right..(y + 1) * size.0]
                        .iter()
                        .all(|pixel| *pixel == PANEL)
                );
            }
            picker.turn(1);
        }
        const { assert!(ROW.y + (ROWS_PER_PAGE - 1) * ROW_STEP + ROW.h < BACK.y) };
        const { assert!(BACK.y + BACK.h <= SETTINGS_PANEL.y + SETTINGS_PANEL.h) };
        assert_eq!(shorten("abcdef", 6), "abcdef");
        assert_eq!(shorten("abcdefg", 6), "abc...");
        assert_eq!(shorten("กขคงจฉช", 5), "กข...");
        assert_eq!(shorten("abcd", 1), "...");
    }
}
