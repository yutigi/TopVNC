//! The host's app windows, as TopVNC hosts list them to viewers and
//! announce the one they serve. See `specs/026-window-streaming/spec.md`.

use crate::protocol::{
    MAX_HOST_WINDOWS, MAX_WINDOW_APP_BYTES, MAX_WINDOW_LIST_BYTES, MAX_WINDOW_PREVIEW_BYTES,
    MAX_WINDOW_PREVIEW_HEIGHT, MAX_WINDOW_PREVIEW_WIDTH, MAX_WINDOW_TITLE_BYTES,
};
use crate::{invalid, tight};
use std::io;

const FLAG_MINIMIZED: u8 = 1 << 0;
const FLAG_CAPTURE_FAILED: u8 = 1 << 1;

/// An app window open on the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostWindow {
    /// The host's number for this window; never 0.
    pub id: u32,
    /// The app's name, such as `notepad`.
    pub app: String,
    pub title: String,
    pub minimized: bool,
    /// The host tried to serve this window and could not capture it.
    pub capture_failed: bool,
}

/// A small picture of a host window, for choosing one. See
/// `specs/027-window-preview-cards/spec.md`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowPreview {
    pub width: u16,
    pub height: u16,
    /// 0x00RRGGBB, row by row. Empty when the host has no picture of the
    /// window: it is minimized, closed, or cannot be captured.
    pub pixels: Vec<u32>,
}

impl WindowPreview {
    pub fn is_empty(&self) -> bool {
        self.pixels.is_empty()
    }
}

/// The payload of a preview rectangle: the length of `jpeg`, a picture of
/// the size in its header, and `jpeg`. Empty `jpeg` means no picture.
pub fn window_preview_body(jpeg: &[u8]) -> io::Result<Vec<u8>> {
    if jpeg.len() > MAX_WINDOW_PREVIEW_BYTES {
        return Err(invalid("window preview is too large"));
    }
    let mut body = Vec::with_capacity(4 + jpeg.len());
    body.extend_from_slice(&(jpeg.len() as u32).to_be_bytes());
    body.extend_from_slice(jpeg);
    Ok(body)
}

/// Whether a preview of this size, with or without a picture, is valid.
pub(crate) fn valid_preview_size(width: u16, height: u16, has_picture: bool) -> bool {
    (width == 0) == (height == 0)
        && (width != 0) == has_picture
        && width <= MAX_WINDOW_PREVIEW_WIDTH
        && height <= MAX_WINDOW_PREVIEW_HEIGHT
}

/// Read a preview whose header said `width` by `height`. The JPEG data
/// must be of exactly that size.
pub(crate) fn decode_window_preview(
    width: u16,
    height: u16,
    jpeg: &[u8],
) -> io::Result<WindowPreview> {
    if !valid_preview_size(width, height, !jpeg.is_empty()) || jpeg.len() > MAX_WINDOW_PREVIEW_BYTES
    {
        return Err(invalid("invalid window preview"));
    }
    if jpeg.is_empty() {
        return Ok(WindowPreview::default());
    }
    let mut bytes = Vec::new();
    tight::decode_jpeg_rect(jpeg, usize::from(width), usize::from(height), &mut bytes)
        .map_err(|_| invalid("invalid window preview"))?;
    let pixels = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&[blue, green, red, _]| u32::from_be_bytes([0, red, green, blue]))
        .collect();
    Ok(WindowPreview {
        width,
        height,
        pixels,
    })
}

/// The app window a host serves instead of a display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServedWindow {
    /// The window's [`HostWindow::id`].
    pub id: u32,
    pub state: WindowState,
}

/// Whether the served window's picture is live. While it is not, viewers
/// keep the last picture and should say why; the host does not serve
/// anything else until a viewer asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowState {
    Live,
    /// The window is minimized or hidden. It is live again once shown.
    Hidden,
    /// The window was closed and does not come back.
    Closed,
    /// Not live for another reason, including codes this viewer does not
    /// know.
    Unavailable,
}

impl WindowState {
    fn code(self) -> u16 {
        match self {
            Self::Live => 1,
            Self::Hidden => 2,
            Self::Closed => 3,
            Self::Unavailable => 4,
        }
    }
}

/// The `x` field and the window number of the status rectangle: state 0 and
/// number 0 while a display is served.
pub fn window_status_fields(served: Option<ServedWindow>) -> (u16, u32) {
    served.map_or((0, 0), |window| (window.state.code(), window.id))
}

/// Read what [`window_status_fields`] wrote. A window has a number and a
/// display has none.
pub(crate) fn parse_window_status(code: u16, id: u32) -> io::Result<Option<ServedWindow>> {
    if (code == 0) != (id == 0) {
        return Err(invalid("invalid window status"));
    }
    let state = match code {
        0 => return Ok(None),
        1 => WindowState::Live,
        2 => WindowState::Hidden,
        3 => WindowState::Closed,
        _ => WindowState::Unavailable,
    };
    Ok(Some(ServedWindow { id, state }))
}

/// `text` on one line without control characters, cut to `max_bytes` with
/// an ellipsis.
fn label(text: &str, max_bytes: usize) -> String {
    const ELLIPSIS: char = '…';
    let mut label = String::new();
    for word in text
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
    {
        if !label.is_empty() {
            label.push(' ');
        }
        label.push_str(word);
        if label.len() > max_bytes {
            let mut end = max_bytes - ELLIPSIS.len_utf8();
            while !label.is_char_boundary(end) {
                end -= 1;
            }
            label.truncate(end);
            label.push(ELLIPSIS);
            break;
        }
    }
    label
}

/// The window count and payload of the list rectangle for the first
/// [`MAX_HOST_WINDOWS`] of `windows`. Names and titles are cleaned and cut
/// to the limits viewers accept.
pub fn window_list_message(windows: &[HostWindow]) -> (u16, Vec<u8>) {
    let mut body = vec![0; 4];
    let mut count = 0;
    for window in windows
        .iter()
        .filter(|window| window.id != 0)
        .take(MAX_HOST_WINDOWS)
    {
        body.extend_from_slice(&window.id.to_be_bytes());
        body.push(
            if window.minimized { FLAG_MINIMIZED } else { 0 }
                | if window.capture_failed {
                    FLAG_CAPTURE_FAILED
                } else {
                    0
                },
        );
        for text in [
            label(&window.app, MAX_WINDOW_APP_BYTES),
            label(&window.title, MAX_WINDOW_TITLE_BYTES),
        ] {
            body.push(text.len() as u8);
            body.extend_from_slice(text.as_bytes());
        }
        count += 1;
    }
    let length = (body.len() - 4) as u32;
    body[..4].copy_from_slice(&length.to_be_bytes());
    (count, body)
}

/// Read the `count` windows in `entries`, the list payload after its length.
pub(crate) fn parse_window_list(count: u16, mut entries: &[u8]) -> io::Result<Vec<HostWindow>> {
    if usize::from(count) > MAX_HOST_WINDOWS || entries.len() > MAX_WINDOW_LIST_BYTES {
        return Err(invalid("window list is too long"));
    }
    let malformed = || invalid("malformed window list");
    let mut take = |length: usize| {
        let (taken, rest) = entries.split_at_checked(length).ok_or_else(malformed)?;
        entries = rest;
        Ok::<_, io::Error>(taken)
    };
    let mut windows = Vec::<HostWindow>::with_capacity(usize::from(count));
    for _ in 0..count {
        let id = take(4)?;
        let id = u32::from_be_bytes([id[0], id[1], id[2], id[3]]);
        if id == 0 || windows.iter().any(|window| window.id == id) {
            return Err(invalid("invalid window number"));
        }
        let flags = take(1)?[0];
        let mut text = |max_bytes: usize| {
            let length = usize::from(take(1)?[0]);
            if length > max_bytes {
                return Err(invalid("window name is too long"));
            }
            std::str::from_utf8(take(length)?)
                .ok()
                .filter(|text| !text.chars().any(char::is_control))
                .map(str::to_owned)
                .ok_or_else(|| invalid("invalid window name"))
        };
        let app = text(MAX_WINDOW_APP_BYTES)?;
        let title = text(MAX_WINDOW_TITLE_BYTES)?;
        windows.push(HostWindow {
            id,
            app,
            title,
            minimized: flags & FLAG_MINIMIZED != 0,
            capture_failed: flags & FLAG_CAPTURE_FAILED != 0,
        });
    }
    if !entries.is_empty() {
        return Err(malformed());
    }
    Ok(windows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: u32, app: &str, title: &str) -> HostWindow {
        HostWindow {
            id,
            app: app.into(),
            title: title.into(),
            minimized: false,
            capture_failed: false,
        }
    }

    /// The payload of a list with one entry, from its raw fields.
    fn entry(id: u32, flags: u8, app: &[u8], title: &[u8]) -> Vec<u8> {
        let mut bytes = id.to_be_bytes().to_vec();
        bytes.push(flags);
        for text in [app, title] {
            bytes.push(text.len() as u8);
            bytes.extend_from_slice(text);
        }
        bytes
    }

    #[test]
    fn window_lists_survive_the_round_trip() {
        let windows = vec![
            window(1, "notepad", "notes.txt - Notepad"),
            HostWindow {
                minimized: true,
                ..window(7, "chrome", "ภาษาไทย")
            },
            HostWindow {
                capture_failed: true,
                ..window(u32::MAX, "", "")
            },
        ];
        let (count, body) = window_list_message(&windows);
        assert_eq!(count, 3);
        assert_eq!(body[..4], ((body.len() - 4) as u32).to_be_bytes());
        assert_eq!(parse_window_list(count, &body[4..]).unwrap(), windows);
        let (count, body) = window_list_message(&[]);
        assert_eq!((count, body.as_slice()), (0, [0; 4].as_slice()));
        assert!(parse_window_list(0, &[]).unwrap().is_empty());
    }

    #[test]
    fn long_lists_and_names_are_cut_to_what_viewers_accept() {
        // Three-byte characters do not divide the limits evenly.
        let long = "ก".repeat(500);
        let windows = (0..200)
            .map(|id| window(id, &long, &long))
            .collect::<Vec<_>>();
        let (count, body) = window_list_message(&windows);
        assert_eq!(usize::from(count), MAX_HOST_WINDOWS);
        assert!(body.len() - 4 <= MAX_WINDOW_LIST_BYTES);
        let parsed = parse_window_list(count, &body[4..]).unwrap();
        // Number 0 means a display, so it is never listed.
        assert_eq!(parsed[0].id, 1);
        for window in parsed {
            assert!(window.app.len() <= MAX_WINDOW_APP_BYTES);
            assert!(window.title.len() <= MAX_WINDOW_TITLE_BYTES);
            assert!(window.app.starts_with('ก') && window.app.ends_with('…'));
        }
        assert_eq!(label(&"a".repeat(64), 64), "a".repeat(64));
        assert_eq!(label(&"a".repeat(65), 64), "a".repeat(61) + "…");
    }

    #[test]
    fn names_are_sent_on_one_line_without_control_characters() {
        let (count, body) =
            window_list_message(&[window(1, "app\0", " two\r\nlines\tand \u{1b}[31m red ")]);
        let parsed = parse_window_list(count, &body[4..]).unwrap();
        assert_eq!(parsed[0].app, "app");
        assert_eq!(parsed[0].title, "two lines and [31m red");
    }

    #[test]
    fn malformed_window_lists_are_rejected() {
        let valid = entry(1, 0, b"app", b"title");
        assert!(parse_window_list(1, &valid).is_ok());
        for length in 0..valid.len() {
            assert!(parse_window_list(1, &valid[..length]).is_err(), "{length}");
        }
        let cases = [
            ("fewer windows than announced", 2, valid.clone()),
            ("more windows than announced", 0, valid.clone()),
            ("trailing data", 1, [valid.clone(), vec![0]].concat()),
            ("number 0", 1, entry(0, 0, b"app", b"title")),
            (
                "a repeated number",
                2,
                [valid.clone(), valid.clone()].concat(),
            ),
            (
                "a long app name",
                1,
                entry(1, 0, &[b'a'; MAX_WINDOW_APP_BYTES + 1], b""),
            ),
            (
                "a long title",
                1,
                entry(1, 0, b"", &[b'a'; MAX_WINDOW_TITLE_BYTES + 1]),
            ),
            ("text that is not UTF-8", 1, entry(1, 0, b"\xff", b"title")),
            ("control characters", 1, entry(1, 0, b"app", b"a\nb")),
            (
                "too many windows",
                MAX_HOST_WINDOWS as u16 + 1,
                (1..=MAX_HOST_WINDOWS as u32 + 1)
                    .flat_map(|id| entry(id, 0, b"", b""))
                    .collect(),
            ),
        ];
        for (case, count, entries) in cases {
            assert!(parse_window_list(count, &entries).is_err(), "{case}");
        }
        // Flags from newer hosts are ignored.
        assert_eq!(
            parse_window_list(1, &entry(1, 0xfc, b"app", b"title")).unwrap(),
            [window(1, "app", "title")]
        );
    }

    #[test]
    fn window_previews_are_read_at_the_size_their_header_gives() {
        let (width, height) = (MAX_WINDOW_PREVIEW_WIDTH, 90);
        let pixels = [200u8, 40, 120].repeat(usize::from(width) * usize::from(height));
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 90)
            .encode(&pixels, width, height, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        let body = window_preview_body(&jpeg).unwrap();
        assert_eq!(body[..4], (jpeg.len() as u32).to_be_bytes());
        let preview = decode_window_preview(width, height, &body[4..]).unwrap();
        assert_eq!((preview.width, preview.height), (width, height));
        assert_eq!(
            preview.pixels.len(),
            usize::from(width) * usize::from(height)
        );
        // JPEG is lossy: the color is close, and in 0x00RRGGBB order.
        let [_, red, green, blue] = preview.pixels[0].to_be_bytes();
        for (channel, sent) in [(red, 200), (green, 40), (blue, 120)] {
            assert!(channel.abs_diff(sent) <= 4, "{:06x}", preview.pixels[0]);
        }
        // No picture.
        assert_eq!(window_preview_body(&[]).unwrap(), [0; 4]);
        assert!(decode_window_preview(0, 0, &[]).unwrap().is_empty());
        for (width, height) in [(width / 2, height), (width, height * 2), (0, 0), (1, 0)] {
            assert!(decode_window_preview(width, height, &jpeg).is_err());
        }
        assert!(window_preview_body(&vec![0; MAX_WINDOW_PREVIEW_BYTES + 1]).is_err());
    }

    #[test]
    fn window_status_names_a_window_exactly_when_one_is_served() {
        for served in [
            None,
            Some(WindowState::Live),
            Some(WindowState::Hidden),
            Some(WindowState::Closed),
            Some(WindowState::Unavailable),
        ] {
            let served = served.map(|state| ServedWindow {
                id: 0x0001_0002,
                state,
            });
            let (code, id) = window_status_fields(served);
            assert_eq!(parse_window_status(code, id).unwrap(), served);
        }
        assert!(parse_window_status(0, 1).is_err());
        assert!(parse_window_status(1, 0).is_err());
        // Codes from newer hosts still mean the picture is not live.
        assert_eq!(
            parse_window_status(99, 5).unwrap().unwrap().state,
            WindowState::Unavailable
        );
    }
}
