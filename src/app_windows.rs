//! Platform-neutral parts of serving one app window instead of a display:
//! numbering windows for viewers, following a window that moves or is
//! resized, keeping input away from other windows, and the pictures
//! viewers choose from. See `specs/026-window-streaming/spec.md` and
//! `specs/027-window-preview-cards/spec.md`.

use crate::desktop_host::{Downscaler, Rect, native_coordinate};
use jpeg_encoder::{ColorType, Encoder as JpegEncoder};
use std::collections::HashMap;
use std::io;
use std::time::{Duration, Instant};
use topvnc::{
    HostWindow, MAX_HOST_WINDOWS, MAX_WINDOW_PREVIEW_BYTES, MAX_WINDOW_PREVIEW_HEIGHT,
    MAX_WINDOW_PREVIEW_WIDTH,
};

/// JPEG qualities for window pictures, tried in order until one fits
/// [`MAX_WINDOW_PREVIEW_BYTES`].
const PREVIEW_QUALITIES: [u8; 3] = [75, 50, 25];

/// The size of a window's picture: the window's own size, made smaller to
/// fit [`MAX_WINDOW_PREVIEW_WIDTH`] by [`MAX_WINDOW_PREVIEW_HEIGHT`] with
/// the same shape.
pub fn preview_size((width, height): (u16, u16)) -> (u16, u16) {
    let (width, height) = (u32::from(width.max(1)), u32::from(height.max(1)));
    let (max_width, max_height) = (
        u32::from(MAX_WINDOW_PREVIEW_WIDTH),
        u32::from(MAX_WINDOW_PREVIEW_HEIGHT),
    );
    if width <= max_width && height <= max_height {
        return (width as u16, height as u16);
    }
    // Whichever side is more over its limit decides.
    let (scaled_width, scaled_height) = if width * max_height >= height * max_width {
        (max_width, (height * max_width + width / 2) / width)
    } else {
        ((width * max_height + height / 2) / height, max_height)
    };
    (scaled_width.max(1) as u16, scaled_height.max(1) as u16)
}

/// A JPEG picture of `image`, 0x00RRGGBB pixels of `size`, for viewers
/// choosing a window, and the picture's size.
pub fn preview_jpeg(image: &[u32], size: (u16, u16)) -> io::Result<((u16, u16), Vec<u8>)> {
    let pixels = usize::from(size.0) * usize::from(size.1);
    if pixels == 0 || image.len() != pixels {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "window picture has no pixels or the wrong size",
        ));
    }
    let target = preview_size(size);
    let mut small = vec![0; usize::from(target.0) * usize::from(target.1)];
    if target == size {
        small.copy_from_slice(image);
    } else {
        Downscaler::new(size, target).scale(
            image,
            &mut small,
            Rect::new(0, 0, i32::from(target.0), i32::from(target.1)),
        );
    }
    let bgra: Vec<u8> = small.iter().flat_map(|pixel| pixel.to_le_bytes()).collect();
    for quality in PREVIEW_QUALITIES {
        let mut jpeg = Vec::new();
        JpegEncoder::new(&mut jpeg, quality)
            .encode(&bgra, target.0, target.1, ColorType::Bgra)
            .map_err(|error| io::Error::other(format!("JPEG encoding failed: {error}")))?;
        if jpeg.len() <= MAX_WINDOW_PREVIEW_BYTES {
            return Ok((target, jpeg));
        }
    }
    Err(io::Error::other("window picture is too large"))
}

/// A new window size is served once it stayed the same for this long...
const RESIZE_SETTLE: Duration = Duration::from_millis(50);
/// ...or, while someone keeps dragging the window's edge, this often.
const RESIZE_INTERVAL: Duration = Duration::from_millis(200);

/// An app window open on the host. `K` identifies it to the OS backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenWindow<K> {
    pub key: K,
    pub app: String,
    pub title: String,
    pub minimized: bool,
}

struct KnownWindow<K> {
    id: u32,
    key: K,
    app: String,
    capture_failed: bool,
}

/// Numbers the host's windows for viewers. Viewers can only ask for a
/// window that was listed, and a number never moves to another window, even
/// when the OS gives a closed window's handle to a new one.
pub struct WindowDirectory<K> {
    last_id: u32,
    known: Vec<KnownWindow<K>>,
}

impl<K> Default for WindowDirectory<K> {
    fn default() -> Self {
        Self {
            last_id: 0,
            known: Vec::new(),
        }
    }
}

impl<K: Copy + Eq> WindowDirectory<K> {
    /// The list viewers get for the windows open now, frontmost first. Only
    /// those and `served`, the window viewers see, keep their numbers.
    pub fn list(&mut self, open: Vec<OpenWindow<K>>, served: Option<u32>) -> Vec<HostWindow> {
        let mut previous = std::mem::take(&mut self.known);
        let mut listed = Vec::new();
        for window in open.into_iter().take(MAX_HOST_WINDOWS) {
            let known = previous.iter().position(|known| known.key == window.key);
            let (id, capture_failed) = match known.map(|index| previous.swap_remove(index)) {
                Some(known) => (known.id, known.capture_failed),
                None => {
                    // Four billion windows later, start over without 0.
                    self.last_id = self.last_id.checked_add(1).unwrap_or(1);
                    (self.last_id, false)
                }
            };
            self.known.push(KnownWindow {
                id,
                key: window.key,
                app: window.app.clone(),
                capture_failed,
            });
            listed.push(HostWindow {
                id,
                app: window.app,
                title: window.title,
                minimized: window.minimized,
                capture_failed,
            });
        }
        self.known.extend(
            previous
                .into_iter()
                .filter(|known| Some(known.id) == served),
        );
        listed
    }

    /// The window viewers know by `id`, and its app's name.
    pub fn find(&self, id: u32) -> Option<(K, &str)> {
        self.known
            .iter()
            .find(|known| known.id == id)
            .map(|known| (known.key, known.app.as_str()))
    }

    /// Remember whether the window could be captured, for the next list.
    pub fn set_capture_failed(&mut self, id: u32, failed: bool) {
        if let Some(known) = self.known.iter_mut().find(|known| known.id == id) {
            known.capture_failed = failed;
        }
    }
}

/// Places pointer events on a window that may move between them. While a
/// button is held, the window's place at the press counts: dragging the
/// title bar moves the window, and placing the pointer on the moved window
/// would move it again by the same distance, over and over.
#[derive(Debug, Default)]
pub struct DragAnchor(Option<Rect>);

impl DragAnchor {
    /// The desktop point under the center of served pixel (`x`, `y`) of a
    /// window now at `current`, served at `served` pixels.
    pub fn place(&self, (x, y): (u16, u16), served: (u16, u16), current: Rect) -> (i32, i32) {
        let area = self.0.unwrap_or(current);
        let axis = |value, served, start: i32, end: i32| {
            let native = u16::try_from(end - start).unwrap_or(0);
            start + i32::from(native_coordinate(value, served, native))
        };
        (
            axis(x, served.0, area.left, area.right),
            axis(y, served.1, area.top, area.bottom),
        )
    }

    /// After each event: whether a button is down now, with the window at
    /// `current`. The release itself is still placed by the drag.
    pub fn hold(&mut self, held: bool, current: Rect) {
        self.0 = held.then(|| self.0.unwrap_or(current));
    }

    /// Forget a drag, as when another window is served.
    pub fn reset(&mut self) {
        self.0 = None;
    }
}

/// Drops button presses that would reach another window. A dropped press
/// stays dropped until its release: it must not turn into a click when the
/// pointer moves on.
#[derive(Debug, Default)]
pub struct PressFilter {
    /// The buttons each client last sent, and the dropped ones among them.
    clients: HashMap<u64, (u16, u16)>,
}

impl PressFilter {
    /// The buttons of `client`'s event that may be injected. `admit` decides
    /// about the new presses it is given, and is only asked when there are
    /// some.
    pub fn filter(&mut self, client: u64, buttons: u16, admit: impl FnOnce(u16) -> bool) -> u16 {
        let (last, dropped) = self.clients.entry(client).or_default();
        let pressed = buttons & !*last;
        *dropped &= buttons;
        if pressed != 0 && !admit(pressed) {
            *dropped |= pressed;
        }
        *last = buttons;
        buttons & !*dropped
    }

    pub fn disconnect(&mut self, client: u64) {
        self.clients.remove(&client);
    }
}

/// Decides when a window's new size is served. Every size change makes
/// viewers replace their whole picture, so sizes that only last a frame,
/// while someone drags the window's edge, are skipped.
#[derive(Debug, Default)]
pub struct ResizePacer {
    pending: Option<PendingSize>,
}

#[derive(Debug)]
struct PendingSize {
    size: (i32, i32),
    first: Instant,
    changed: Instant,
}

impl ResizePacer {
    /// The window has another size than the one served.
    pub fn changed(&mut self, size: (i32, i32), now: Instant) {
        match &mut self.pending {
            Some(pending) if pending.size == size => {}
            Some(pending) => {
                pending.size = size;
                pending.changed = now;
            }
            None => {
                self.pending = Some(PendingSize {
                    size,
                    first: now,
                    changed: now,
                });
            }
        }
    }

    /// The window has the size served.
    pub fn unchanged(&mut self) {
        self.pending = None;
    }

    /// Whether it is time to serve the window's present size. Forgets the
    /// change then.
    pub fn take_due(&mut self, now: Instant) -> bool {
        self.pending
            .take_if(|pending| {
                now.saturating_duration_since(pending.changed) >= RESIZE_SETTLE
                    || now.saturating_duration_since(pending.first) >= RESIZE_INTERVAL
            })
            .is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use topvnc::{BUTTON_LEFT, BUTTON_RIGHT, BUTTON_WHEEL_UP};

    fn open(key: u8, title: &str) -> OpenWindow<u8> {
        OpenWindow {
            key,
            app: format!("app{key}"),
            title: title.into(),
            minimized: false,
        }
    }

    fn ids(windows: &[HostWindow]) -> Vec<u32> {
        windows.iter().map(|window| window.id).collect()
    }

    #[test]
    fn pictures_keep_the_window_shape_within_the_limits() {
        let max = (MAX_WINDOW_PREVIEW_WIDTH, MAX_WINDOW_PREVIEW_HEIGHT);
        for (window, picture) in [
            ((1920, 1080), (320, 180)),
            ((1080, 1920), (135, 240)),
            ((640, 480), max),
            ((320, 240), max),
            ((200, 100), (200, 100)),
            ((8192, 1), (320, 1)),
            ((1, 8192), (1, 240)),
            ((0, 0), (1, 1)),
        ] {
            assert_eq!(preview_size(window), picture, "{window:?}");
        }
    }

    #[test]
    fn pictures_are_small_jpegs_that_viewers_read() {
        // Noise compresses badly, so the quality has to drop for the
        // picture to fit.
        let mut seed = 1u32;
        let noise: Vec<u32> = (0..1600 * 1200)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                seed >> 8
            })
            .collect();
        let ((width, height), jpeg) = preview_jpeg(&noise, (1600, 1200)).unwrap();
        assert_eq!((width, height), (320, 240));
        assert!(jpeg.len() <= MAX_WINDOW_PREVIEW_BYTES, "{}", jpeg.len());
        let plain = vec![0x00c0_4080; 900 * 300];
        let (size, jpeg) = preview_jpeg(&plain, (900, 300)).unwrap();
        assert_eq!(size, (320, 107));
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
        assert!(preview_jpeg(&plain, (900, 299)).is_err());
        assert!(preview_jpeg(&[], (0, 0)).is_err());
    }

    #[test]
    fn windows_keep_their_numbers_while_they_are_open() {
        let mut directory = WindowDirectory::default();
        assert_eq!(directory.find(1), None);
        let first = directory.list(vec![open(10, "a"), open(20, "b")], None);
        assert_eq!(ids(&first), [1, 2]);
        assert_eq!(first[1].title, "b");
        // Another order and title, and a new window in front.
        let second = directory.list(vec![open(30, "c"), open(20, "B"), open(10, "a")], None);
        assert_eq!(ids(&second), [3, 2, 1]);
        assert_eq!(second[1].title, "B");
        assert_eq!(directory.find(2), Some((20, "app20")));
    }

    #[test]
    fn a_closed_windows_number_is_not_given_to_another_window() {
        let mut directory = WindowDirectory::default();
        directory.list(vec![open(10, "a"), open(20, "b")], None);
        assert_eq!(ids(&directory.list(vec![open(20, "b")], None)), [2]);
        assert_eq!(directory.find(1), None);
        // The OS uses the same handle again.
        assert_eq!(
            ids(&directory.list(vec![open(10, "new"), open(20, "b")], None)),
            [3, 2]
        );
        assert_eq!(directory.find(1), None);
    }

    #[test]
    fn the_served_window_stays_known_while_it_is_not_listed() {
        let mut directory = WindowDirectory::default();
        directory.list(vec![open(10, "a"), open(20, "b")], None);
        assert!(directory.list(Vec::new(), Some(2)).is_empty());
        assert_eq!(directory.find(1), None);
        assert_eq!(directory.find(2), Some((20, "app20")));
        assert_eq!(ids(&directory.list(vec![open(20, "b")], Some(2))), [2]);
    }

    #[test]
    fn capture_failures_are_listed_until_the_window_is_captured() {
        let mut directory = WindowDirectory::default();
        let failed = |windows: Vec<HostWindow>| windows[0].capture_failed;
        assert!(!failed(directory.list(vec![open(10, "a")], None)));
        directory.set_capture_failed(1, true);
        directory.set_capture_failed(99, true);
        assert!(failed(directory.list(vec![open(10, "a")], None)));
        directory.set_capture_failed(1, false);
        assert!(!failed(directory.list(vec![open(10, "a")], None)));
    }

    #[test]
    fn the_directory_is_bounded() {
        let mut directory = WindowDirectory::default();
        for round in 0..5u32 {
            let open = (0..300)
                .map(|index| OpenWindow {
                    key: round * 1000 + index,
                    app: String::new(),
                    title: String::new(),
                    minimized: false,
                })
                .collect();
            assert_eq!(directory.list(open, Some(1)).len(), MAX_HOST_WINDOWS);
            assert!(directory.known.len() <= MAX_HOST_WINDOWS + 1);
        }
    }

    #[test]
    fn pointer_positions_follow_a_window_that_moves() {
        let anchor = DragAnchor::default();
        let served = (200, 100);
        let place = |left, top| {
            anchor.place(
                (50, 25),
                served,
                Rect::new(left, top, left + 200, top + 100),
            )
        };
        assert_eq!(place(1000, 300), (1050, 325));
        // Displays left of the main one have negative coordinates.
        assert_eq!(place(-900, -40), (-850, -15));
        // At half the size, a served pixel covers two of the window's.
        assert_eq!(
            anchor.place((50, 25), (100, 50), Rect::new(10, 20, 210, 120)),
            (111, 71)
        );
        // Outside the picture, and a window without an area.
        assert_eq!(
            anchor.place((999, 999), served, Rect::new(0, 0, 200, 100)),
            (199, 99)
        );
        assert_eq!(anchor.place((5, 5), served, Rect::new(7, 8, 7, 8)), (7, 8));
    }

    /// The host moves the window by as much as the pointer moved during a
    /// title-bar drag, as Windows does. The window must end up moved by the
    /// distance the viewer's pointer moved.
    #[test]
    fn dragging_the_title_bar_moves_the_window_with_the_pointer() {
        let size = (400, 300);
        let (mut left, mut top) = (100, 200);
        let area = |left, top| Rect::new(left, top, left + 400, top + 300);
        let mut anchor = DragAnchor::default();
        let mut pointer = anchor.place((50, 10), size, area(left, top));
        anchor.hold(true, area(left, top));
        for (x, y) in [(51, 10), (55, 12), (60, 20), (80, 40)] {
            let moved = anchor.place((x, y), size, area(left, top));
            anchor.hold(true, area(left, top));
            left += moved.0 - pointer.0;
            top += moved.1 - pointer.1;
            pointer = moved;
        }
        assert_eq!((left, top), (130, 230));
        // The release lands where the drag ended.
        assert_eq!(anchor.place((80, 40), size, area(left, top)), pointer);
        anchor.hold(false, area(left, top));
        // Afterward the window's new place counts.
        assert_eq!(anchor.place((80, 40), size, area(left, top)), (210, 270));
        anchor.hold(true, area(0, 0));
        anchor.reset();
        assert_eq!(anchor.place((1, 1), size, area(50, 50)), (51, 51));
    }

    #[test]
    fn a_dropped_press_stays_dropped_until_it_is_released() {
        let mut filter = PressFilter::default();
        let unasked = |_| -> bool { panic!("nothing was pressed") };
        assert_eq!(filter.filter(1, 0, unasked), 0);
        assert_eq!(filter.filter(1, BUTTON_LEFT, |_| false), 0);
        // Moving on with the button down does not turn into a click.
        assert_eq!(filter.filter(1, BUTTON_LEFT, unasked), 0);
        // Another button is judged on its own.
        assert_eq!(
            filter.filter(1, BUTTON_LEFT | BUTTON_RIGHT, |pressed| pressed
                == BUTTON_RIGHT),
            BUTTON_RIGHT
        );
        assert_eq!(filter.filter(1, BUTTON_RIGHT, unasked), BUTTON_RIGHT);
        assert_eq!(filter.filter(1, 0, unasked), 0);
        assert_eq!(filter.filter(1, BUTTON_LEFT, |_| true), BUTTON_LEFT);
        // Clients are independent, and wheel steps count as presses.
        assert_eq!(filter.filter(2, BUTTON_WHEEL_UP, |_| false), 0);
        assert_eq!(filter.filter(1, BUTTON_LEFT, unasked), BUTTON_LEFT);
        filter.disconnect(2);
        assert_eq!(filter.clients.len(), 1);
    }

    #[test]
    fn sizes_are_served_once_they_settle_or_at_intervals_during_a_drag() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut pacer = ResizePacer::default();
        assert!(!pacer.take_due(at(0)));
        pacer.changed((300, 200), at(0));
        pacer.changed((300, 200), at(40));
        assert!(!pacer.take_due(at(49)));
        assert!(pacer.take_due(at(50)));
        assert!(!pacer.take_due(at(51)));
        // A size that returns to the served one needs nothing.
        pacer.changed((310, 200), at(60));
        pacer.unchanged();
        assert!(!pacer.take_due(at(500)));
        // A new size every 10 ms for a second is followed now and then.
        let served = (0..100)
            .filter(|step| {
                let now = at(1000 + step * 10);
                pacer.changed((400 + *step as i32, 200), now);
                pacer.take_due(now)
            })
            .count();
        assert!((3..=5).contains(&served), "{served}");
    }
}
