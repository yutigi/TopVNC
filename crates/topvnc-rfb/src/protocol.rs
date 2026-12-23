//! RFB numbers shared by TopVNC's client and its embedded server.

pub const RAW_ENCODING: i32 = 0;
pub const ZLIB_ENCODING: i32 = 6;
pub const SERVE_SCALE_ENCODING: i32 = 0x5456_4e53;
pub const SERVE_SCALE_FENCE: &[u8] = b"TopVNC.Scale/1:";
pub const SERVE_DISPLAY_ENCODING: i32 = 0x5456_4e44;
pub const SERVE_DISPLAY_FENCE: &[u8] = b"TopVNC.Display/1:";
/// TopVNC private pseudo-encoding (TVNC): whether the host can capture its
/// desktop. A payload-free rectangle with `x` = [`crate::CaptureStatus`]
/// code and `y` = width = height = 0.
pub const CAPTURE_STATUS_ENCODING: i32 = 0x5456_4e43;
/// TopVNC private pseudo-encoding (TVNI): whether the host's operating
/// system accepts the input it injects. A payload-free rectangle with `x` =
/// [`crate::InputStatus`] code and `y` = width = height = 0.
pub const INPUT_STATUS_ENCODING: i32 = 0x5456_4e49;
/// TopVNC private pseudo-encoding (TVNW): the app window the host serves
/// (`y` = 0), or the windows it can serve (`y` = [`WINDOW_LIST_KIND`]).
/// Offered only to viewers that logged in with a password.
pub const SERVE_WINDOW_ENCODING: i32 = 0x5456_4e57;
/// The `y` field of a [`SERVE_WINDOW_ENCODING`] rectangle with the window
/// list; its payload is a 32-bit length and that many bytes.
pub const WINDOW_LIST_KIND: u16 = 1;
pub const SERVE_WINDOW_FENCE: &[u8] = b"TopVNC.Window/1:";
/// The most host windows one list describes.
pub const MAX_HOST_WINDOWS: usize = 64;
pub const MAX_WINDOW_APP_BYTES: usize = 64;
pub const MAX_WINDOW_TITLE_BYTES: usize = 200;
/// The largest window list payload, without its length: for each window a
/// number, flags, and two texts with their lengths.
pub const MAX_WINDOW_LIST_BYTES: usize =
    MAX_HOST_WINDOWS * (4 + 1 + 1 + MAX_WINDOW_APP_BYTES + 1 + MAX_WINDOW_TITLE_BYTES);
/// TopVNC private pseudo-encoding (TVNP): small pictures of the host's app
/// windows, for viewers choosing one. `x` and `y` are the high and low 16
/// bits of a window number, or both 0 for the host's offer, which has no
/// payload. See `specs/027-window-preview-cards/spec.md`.
pub const WINDOW_PREVIEW_ENCODING: i32 = 0x5456_4e50;
/// The largest preview; it keeps the shape of its window.
pub const MAX_WINDOW_PREVIEW_WIDTH: u16 = 320;
pub const MAX_WINDOW_PREVIEW_HEIGHT: u16 = 240;
/// The most JPEG bytes in one preview.
pub const MAX_WINDOW_PREVIEW_BYTES: usize = 64 * 1024;
/// TopVNC private pseudo-encoding (TVNA): the sound a host offers. A
/// payload-free rectangle with `x` = [`crate::AudioSet`] code and `y` =
/// width = height = 0. Offered only to viewers that logged in with a
/// password. See `specs/030-audio-forwarding/spec.md`.
pub const AUDIO_ENCODING: i32 = 0x5456_4e41;
/// Message type of sound in both directions, used only after the offer:
/// an operation, a 16-bit length, and that many bytes.
pub const AUDIO_MESSAGE: u8 = 176;
/// The viewer turns host sound and its microphone on or off.
pub const AUDIO_SELECT_OPERATION: u8 = 0;
/// A block of host sound.
pub const AUDIO_SOUND_OPERATION: u8 = 1;
/// A block of the viewer's microphone.
pub const AUDIO_MICROPHONE_OPERATION: u8 = 2;
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
/// Samples per channel in a block: 10 ms.
pub const AUDIO_BLOCK_FRAMES: usize = 480;
/// One channel: a sample, a step index, and four bits per sample.
pub const MICROPHONE_BLOCK_BYTES: usize = 3 + AUDIO_BLOCK_FRAMES / 2;
/// Two channels, one after the other.
pub const SOUND_BLOCK_BYTES: usize = 2 * MICROPHONE_BLOCK_BYTES;
/// The most host displays the display capability describes.
pub const MAX_SERVED_DISPLAYS: u8 = 16;
pub const MAX_FRAMEBUFFER_DIMENSION: u16 = 8192;
pub const MAX_FRAMEBUFFER_PIXELS: usize = 33_554_432;
pub const MAX_NAME_BYTES: usize = 4096;
/// The largest server clipboard text a client accepts.
pub const MAX_SERVER_CUT_TEXT_BYTES: usize = 1_048_576;
/// The longest clipboard text either side sends or accepts, in UTF-8 bytes.
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 1_048_576;
/// The largest Extended Clipboard message either side accepts: its flags and
/// text that does not compress.
pub const MAX_EXTENDED_CUT_TEXT_BYTES: usize = 4 + MAX_CLIPBOARD_TEXT_BYTES + 65_536;
pub const SERVER_CUT_TEXT_MESSAGE: u8 = 3;
pub const CLIENT_CUT_TEXT_MESSAGE: u8 = 6;
/// Pseudo-encoding (Extended Clipboard): clipboard text as UTF-8, in CutText
/// messages with a negative length.
pub const EXTENDED_CLIPBOARD_ENCODING: i32 = 0xc0a1_e5ce_u32 as i32;
pub const DESKTOP_SIZE_ENCODING: i32 = -223;
/// Pseudo-encoding: the client understands Fence messages.
pub const FENCE_ENCODING: i32 = -312;
/// Pseudo-encoding: the client understands ContinuousUpdates.
pub const CONTINUOUS_UPDATES_ENCODING: i32 = -313;
/// Message type of EnableContinuousUpdates (client) and
/// EndOfContinuousUpdates (server).
pub const CONTINUOUS_UPDATES_MESSAGE: u8 = 150;
pub const FENCE_MESSAGE: u8 = 248;
pub const FENCE_BLOCK_BEFORE: u32 = 1 << 0;
pub const FENCE_BLOCK_AFTER: u32 = 1 << 1;
pub const FENCE_SYNC_NEXT: u32 = 1 << 2;
pub const FENCE_REQUEST: u32 = 1 << 31;
pub const FENCE_SUPPORTED_FLAGS: u32 = FENCE_BLOCK_BEFORE | FENCE_BLOCK_AFTER | FENCE_SYNC_NEXT;
pub const MAX_FENCE_PAYLOAD: usize = 64;
/// Pseudo-encoding (QEMU Pointer Motion Change): the client can send
/// relative pointer motion when the server asks for it.
pub const POINTER_MOTION_CHANGE_ENCODING: i32 = -257;
/// Pseudo-encoding: the client can send extended PointerEvents with the
/// back and forward buttons.
pub const EXTENDED_MOUSE_BUTTONS_ENCODING: i32 = -316;
/// Relative PointerEvent coordinates are deltas offset by this value.
pub const RELATIVE_POINTER_ORIGIN: i32 = 0x7fff;
/// Largest delta one relative PointerEvent carries; larger motion is split.
/// Relative coordinates therefore lie in 0x4000..=0xbffe, and absolute ones
/// below `MAX_FRAMEBUFFER_DIMENSION`, so the server can tell which mode a
/// client used for every event, including ones in flight at a mode change.
pub const MAX_RELATIVE_DELTA: i32 = 0x3fff;
const _: () =
    assert!((MAX_FRAMEBUFFER_DIMENSION as i32) < RELATIVE_POINTER_ORIGIN - MAX_RELATIVE_DELTA);
/// Marks an extended PointerEvent in *button-mask* once ExtendedMouseButtons
/// is negotiated; otherwise the bit is the back button.
pub const EXTENDED_POINTER_MARKER: u8 = 0x80;
/// The compression level the client requests with Tight: fast zlib, since
/// most gaming content is sent as JPEG anyway.
pub const CLIENT_TIGHT_COMPRESS_LEVEL: u8 = 1;

/// Pointer buttons as input events carry them: bits 0-6 as in RFB's
/// *button-mask*, then back and forward.
pub const BUTTON_LEFT: u16 = 1 << 0;
pub const BUTTON_MIDDLE: u16 = 1 << 1;
pub const BUTTON_RIGHT: u16 = 1 << 2;
pub const BUTTON_WHEEL_UP: u16 = 1 << 3;
pub const BUTTON_WHEEL_DOWN: u16 = 1 << 4;
pub const BUTTON_WHEEL_LEFT: u16 = 1 << 5;
pub const BUTTON_WHEEL_RIGHT: u16 = 1 << 6;
pub const BUTTON_BACK: u16 = 1 << 7;
pub const BUTTON_FORWARD: u16 = 1 << 8;
