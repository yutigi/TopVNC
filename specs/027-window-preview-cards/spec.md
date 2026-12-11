# Choose an app window from cards with pictures

## Scope

The APPS tab ([spec 026](../026-window-streaming/spec.md)) lists the host's windows by app name and title. Several windows of one app, such as browser windows or game launchers, look alike in a list. This feature adds a second way to show them: **cards** with a small picture of each window.

This covers:

- **Protocol:** a private pseudo-encoding with which TopVNC hosts send small pictures of the windows a viewer asks for.
- **Windows hosts:** take one picture of a window on request, without the windows covering it.
- **Native viewer:** **LIST** and **CARDS** buttons in the APPS tab, cards with pictures, and a highlight under the pointer. The viewer remembers the choice.

Out of scope for now:

- **Pictures in the web client.** It does not choose windows ([spec 026](../026-window-streaming/spec.md)). It advertises the encoding, so the host announces pictures to it, but it never asks for any.
- **macOS hosts.** They do not offer windows.
- **Live video in the cards.** Pictures are refreshed every few seconds while the cards are shown.

## Decisions

| Question | Decision |
| --- | --- |
| Real pictures or app names only? | **Real pictures** from the host, which needs a protocol addition. Cards fall back to the app's first letter where there is no picture. |
| Which windows are pictured? | **Only the cards shown**, on request. Pictures of all 64 windows would cost bandwidth, and host capture time, that nobody looks at. |
| How fresh? | **Asked for when a card is shown, and again every 3 seconds** while it stays shown. |
| Default view? | **Cards.** The view is saved in the viewer's settings (`apps-view`) when changed. |
| Older hosts and viewers? | Pictures have **their own offer**: a viewer asks only a host that offered them, and a host sends them only to a viewer that advertised them. Either side without it keeps working as before. |

## Protocol

TopVNC private pseudo-encoding `0x54564e50` (TVNP). A viewer that advertises it, together with TVNW ([spec 026](../026-window-streaming/spec.md)), accepts two kinds of rectangle:

- **Offer, `x` = `y` = `width` = `height` = 0, no payload.** Sent with the TVNW offer by hosts that can take pictures of their windows, so only to viewers that logged in with a password.
- **Picture, `x` and `y` = the high and low 16 bits of a window number (not 0).** `width` and `height` are the picture's size, at most 320 × 240, and keep the window's shape. The payload is a 32-bit length and then a baseline JPEG of exactly that size, at most 64 KiB. A size of 0 × 0 with length 0 means the host has no picture: the window is minimized, hidden, closed, or cannot be captured.

The request is a Fence request like those of spec 026: ASCII `TopVNC.Window/1:`, a byte of 2, and a window number. Each request is answered by one picture, which is newer than the request.

Rules:

- The viewer ends the session on an offer with a size, a picture larger than 320 × 240 or 64 KiB, a size without a picture or a picture without a size, and JPEG data that is malformed or of another size than the header says. All are checked before the JPEG is buffered or decoded, except the last.
- The host ends the session on a picture request from a viewer that did not advertise TVNP, before it offered pictures, or with window number 0.
- The host keeps at most 64 requests, the newest, and the latest picture of at most 64 windows. A session waits for at most 64 pictures.
- Older hosts end the session on an unknown window request, so the viewer never asks a host that did not offer pictures.

## Windows host

- A thread of its own takes the pictures, one at a time, so the served picture never waits for them. It starts with the first request.
- Each picture is a Windows.Graphics.Capture session of its own that ends after its first frame, so windows covering the window are not in it. Menus and dialogs of the window are not added. The graphics device is kept between pictures.
- Only windows from the last list can be pictured. Minimized and hidden windows get an empty picture at once. A window that delivers no frame within 0.5 seconds also gets an empty picture.
- The picture is area-averaged down to fit 320 × 240 and encoded as JPEG at quality 75, then 50 and 25 if it would exceed 64 KiB.
- A request for a window whose picture is being taken is answered by that picture.

## Native viewer

- The APPS tab has **LIST** and **CARDS** buttons right of *All viewers see your choice*. Where the panel is too narrow for both, the note is drawn smaller.
- **Full desktop** stays a row at the top in both views.
- Cards are at least 200 pixels wide and fill the panel, which is up to 1040 pixels wide. They show up to 4 rows. The picture area is 16:9, and lower in a viewer too short for a whole card. The mouse wheel scrolls by rows, and **PREV** and **NEXT** by pages.
- A card shows the window's picture, as large as it fits, or the app's first letter while there is none, and the app name and title below. Over the picture, a badge says *Shown*, *Opening*, *Minimized*, *Closed*, or *Cannot capture*, the last in the error color. The window shown is in the accent color, as in the list. Closed windows are dimmed and show no picture.
- The row or card under the pointer is highlighted in both views.
- Pictures are asked for only while the cards are open, for the open windows shown that are not minimized. A minimized window keeps a picture received before.

## Acceptance criteria

- [x] Scope and acceptance criteria are recorded here.
- [x] The viewer can switch between list and cards, and keeps the choice between sessions.
- [x] Cards show a picture of each window shown, from Windows hosts, without the windows covering it.
- [x] Pictures are sent only on request, only to viewers that logged in, and only between sides that both support them.
- [x] Picture sizes, lengths, and counts are limited, and malformed pictures and requests are rejected, with tests.
- [x] Older hosts and viewers keep working: without pictures, cards show the app's first letter.
- [ ] The cards are used with real apps and games on a live host, with the viewer clicked by hand.
- [ ] The host's CPU and GPU use while the cards are open is measured with real apps.

## Validation

Checked on one computer with Windows 11 build 26200, in the development profile.

| What | How | Result |
| --- | --- | --- |
| Picture messages, limits, malformed pictures, and requests | Automated tests in `topvnc-rfb` | Passed |
| Offers, requests, and pictures between a server and a viewer, and requests that end the session | Automated tests in `topvnc` | Passed |
| Picture size and JPEG encoding | Automated tests in `topvnc` | Passed |
| Card layout at several viewer sizes, clicks, scrolling, the view buttons, the highlight, pictures drawn in their frames, and which pictures are asked for | Automated tests; the panel also inspected as rendered by `examples/capture_session_ui.rs` | Passed |
| A covered window pictured without the window covering it, 20 times in a row, and no picture while minimized or closed | `the_camera_pictures_one_window_without_the_others` (live, ignored by default) | Passed |
| A viewer asks a live host for pictures and gets them, and empty ones for a minimized and a closed window | `viewers_get_pictures_of_the_windows_they_ask_for` (live, ignored by default) | Passed |
| The cards in a running viewer, connected to a live host | By hand | **Not done yet** |

Single runs: the first picture took about 260 ms, including the graphics device, and later ones about 50 ms. A test window of about 500 × 400 pixels became a 297 × 240 JPEG of about 4.5 KB in about 1 ms. Over loopback, a viewer had a picture 20 to 80 ms after asking. Nothing is claimed about the host's load while the cards are open until it is measured.

Run the live tests one at a time:

```sh
cargo test --bin topvnc -- --ignored --nocapture --test-threads=1 the_camera_pictures_one_window_without_the_others
cargo test --bin topvnc -- --ignored --nocapture --test-threads=1 viewers_get_pictures_of_the_windows_they_ask_for
```
