# Stream only a selected host window

## Scope

Requested in [issue #40](https://github.com/yutigi/TopVNC/issues/40): from the viewer, choose one app window on the host and receive only that window instead of the whole desktop. The goal is less bandwidth, lower latency, and higher FPS.

This covers:

- **Windows hosts:** list the open windows, capture one of them, and send input to it.
- **Native viewer:** choose a window with an on-screen button or in the F8 panel.

Out of scope for now:

- **macOS hosts.** They do not offer viewer display switching either ([spec 013](../013-multi-monitor/spec.md)), so there would be no way back from a window to a display. F8 shows *Not offered by this host*.
- **Choosing a window in the web client.** It follows a window another viewer chose and can switch back to a display.
- **Saved window choices.** The host always starts with its configured display.

## Decisions

The issue left three questions open.

| Question | Decision |
| --- | --- |
| Shared or per-viewer selection? | **Shared**, like the display and the served size: the last request wins. Per-viewer selection needs a separate capture and encoder for each viewer. |
| Menus, pop-ups, and dialogs? | **Included**, if they belong to the selected window, and cut off at its edges. A dialog with a title can also be chosen on its own. |
| Web client? | **Native viewer first.** The web client only gains the way back to a display. |

## Protocol

TopVNC private pseudo-encoding `0x54564e57` (TVNW). A viewer that advertises it accepts two kinds of rectangle, told apart by `y`:

- **Status, `y` = 0, no payload.** `x` is the state: 0 = a display is served, 1 = the window is live, 2 = it is minimized or hidden, 3 = it closed. Other codes mean the window's picture is not live. `width` and `height` are the high and low 16 bits of the window's number, which is 0 only in state 0. The first status is also the host's offer.
- **List, `y` = 1.** `x` and `height` are 0 and `width` is the number of windows, at most 64. The payload is a 32-bit length and then, for each window, frontmost first: its number (32 bits, not 0), flags (8 bits), and its app name and title, each as an 8-bit length and UTF-8 text. Flag bit 0 = minimized, bit 1 = the host could not capture it. App names have at most 64 bytes and titles at most 200.

Requests are standard Fence requests whose payload is ASCII `TopVNC.Window/1:` followed by either one zero byte (send the list) or a byte of 1 and a window number (serve that window). A display request, as in spec 013, switches back.

Rules:

- The host offers windows only to viewers that logged in with a password. Titles can contain private information, so a host started with `--allow-insecure` offers nothing.
- The list is sent only to a viewer that asks, once per request. The native viewer asks while its window list is open.
- The host ends the session on a request that was not negotiated or offered, came from a viewer without DesktopSize, or is malformed. The viewer ends the session on a malformed status or list.
- Window numbers are made up by the host and not reused while it runs. They are not window handles, so a viewer cannot ask for a window the host did not list, and a closed window's number cannot come to mean another window.

## Windows host

### Capture

- Windows.Graphics.Capture captures the window by itself, so windows covering it are never in its picture. Frames are copied to the CPU only where Windows reports changes (Windows 11 24H2 and newer), and in full otherwise. The existing tile comparison still sends only changed pixels.
- The display capture stops while a window is served. It stops only after the window delivered a first picture, so a window that cannot be captured leaves the stream as it was, and the list marks it.
- A changed window size restarts the capture and the served image at the new size. While someone drags a window's edge, sizes are followed a few times per second rather than on every frame.
- Dialogs, tooltips, menus, and drop-down lists of the window are windows of their own. TopVNC captures each one and draws it over the selected window. Windows 11 24H2 can add owned windows by itself, but leaves some out (see [Findings](#findings)), so TopVNC does not use that.
- Minimizing, hiding, or closing the window keeps the last picture and announces the state. The host goes back to a display only when a viewer asks. Restoring the window resumes the stream, and choosing a minimized window again restores it.
- Viewers without this capability are told *capture unavailable* ([spec 019](../019-display-recovery/spec.md)) while the window is not live.

### Input

The viewer sees only the selected window, so input must not reach another one.

- Pointer positions are placed using the window's position at that moment. While a button is held, the position from the press is used, so dragging the title bar moves the window with the pointer instead of running away from it.
- Before a button press, wheel step, or key press, the host checks that the selected window (or a menu or dialog of it) would receive it. If not, it brings the window to the front and checks again. If that fails, the press is dropped and viewers are told that the host rejects input.
- Releases are always delivered, so nothing stays held.
- While the window is minimized, hidden, or closed, presses and motion are dropped.

### Limits

- A window that is always on top and covers the selected one keeps its clicks. The press is dropped and the viewer is told.
- Parts of the window outside the host's displays are visible in the stream but cannot be clicked.
- Windows on other virtual desktops are not listed.
- Games in exclusive full screen, and windows that exclude themselves from capture, may not be capturable.
- With the host service ([spec 020](../020-windows-host-service/spec.md)), which runs as SYSTEM, choosing a window has not been tested.

## Native viewer

Choosing a window is a main feature, so it is one click away. The first version had a thin **App** row among the F8 settings, with titles in the smallest type, and was hard to find and to read.

- An on-screen **APPS** button, in the accent color, is left of **F8 SETTINGS** while the host offers windows. It hides with it while the pointer is locked.
- The F8 panel has two tabs, **APPS** and **SETTINGS**. The APPS button opens the first. F8 and F8 SETTINGS open the second.
- APPS lists **Full desktop** and then the windows, each with its first letter, app name, and title. What is served is highlighted. The panel is up to 720 pixels wide and shows 2 to 12 windows, depending on the viewer's size. The mouse wheel scrolls by single windows, and **Full desktop** stays on top. The list refreshes while it is open.
- The windows can also be shown as cards with a picture of each window; see [spec 027](../027-window-preview-cards/spec.md).
- The panel closes when the chosen window is live. If the host cannot capture the window, the panel stays open and the list says so.
- Display buttons in SETTINGS are not highlighted while a window is served. Any of them switches back, like **Full desktop**, which returns to the display served before.
- While the window is not live, a notice over the picture and the title say why.
- For hosts that do not offer windows, APPS says *Not offered by this host*. For connections without a password, it says *Needs a host password*.

## Acceptance criteria

- [x] This spec is recorded before implementation.
- [x] Only the selected window's pixels are sent. Other windows, including ones covering it, do not appear in the stream.
- [ ] Moving the window keeps the stream and pointer position correct. Resizing it updates the viewer's image size.
- [ ] Clicks and keys reach the selected window, including when it was not in front on the host.
- [x] Closing or minimizing the window shows a clear state in the viewer. The host never switches to the full desktop without the user choosing it.
- [x] The window list is sent only to authenticated viewers. List length and title length are limited, and malformed messages are rejected, with tests.
- [ ] Bandwidth, FPS, and input-to-display latency are measured against full-display streaming of the same app, on the same host and link.
- [x] Other VNC servers and older hosts keep working and show the option as unavailable.

## Validation

Checked on one computer with Windows 11 build 26200. The live tests are ignored by default, because they open windows on the desktop.

| What | How | Result |
| --- | --- | --- |
| Messages, limits, malformed input, and offers only after a password login | Automated tests in `topvnc-rfb`, `topvnc`, and `topvnc-web` | Passed |
| Window list, clicks in it, and notices in the native viewer | Automated tests; the panel also inspected as rendered by `examples/capture_session_ui.rs` | Passed |
| A viewer session over loopback: choose a covered window, repaint, move and resize it, choose another, minimize, restore, close, and go back to the display | `viewers_see_only_the_window_they_choose` | Passed |
| Menus in the picture, and not those of other windows | `a_window_is_captured_without_the_others` | Passed |
| Dialogs in the picture, and repeated capture starts and stops | `captures_start_and_stop_many_times` | Passed |
| The check that a press would reach the window | `input_is_admitted_only_where_the_window_would_get_it` | Passed |
| Clicks, keys, and dragging from a viewer, with the window behind others, and drop-down lists in the picture | `viewers_choose_and_control_one_window` | **Not run yet** |
| Bandwidth and FPS against the display | `one_window_is_measured_against_its_display` | **Not run yet** |
| Input-to-display latency against the display | `input_latency_is_measured_for_one_window_and_its_display` | **Not run yet** |
| The APPS button, both tabs, scrolling, choosing a window, going back to the desktop, and the notice for a closed window, in a running viewer | Mouse messages posted to the viewer, connected to a synthetic host with made-up windows, and screenshots of it | Passed |
| Real apps and games | By hand | **Not done yet** |

The three tests that were not run cover the desktop, and two of them also take the keyboard focus. They wait until nobody has used the computer for a few minutes (`TOPVNC_TEST_IDLE_SECONDS` changes that). Run one at a time, the measurements in release mode:

```sh
cargo test --release --bin topvnc -- --ignored --nocapture --test-threads=1 NAME
```

Until the measurements are recorded here, nothing is claimed about bandwidth, FPS, or latency.

Single runs of the capture test, in the development profile: first picture after about 160 ms, a repaint after 8 ms, a menu after 59 ms, a new size after 91 to 110 ms, and a list of 13 windows in 2.5 ms.

## Findings

Checked on Windows 11 build 26200, with a small test program before implementation and with the live tests after it:

- A window covering the captured one does not appear in its frames.
- The frame covers exactly the window's DWM extended frame bounds, also when maximized, so those place the pointer.
- With `IncludeSecondaryWindows`, owned pop-ups are part of the frame, but owned windows with a title bar are not, and neither is a pop-up while another window covers the main one. A classic menu (`#32768`) has no owner and is not included, but can be captured by itself.
- After a resize, recreating the frame pool delivers nothing until the app draws again. A new capture session delivers a full frame at once.
- The Windows Runtime must stay loaded for the life of the process. Initializing it per thread let it unload between captures, which crashed the host after a few of them.
- `GetWindowTextW` waits for the window's thread if the window belongs to the same process. The host lists TopVNC's own window too, so it reads titles with `InternalGetWindowText`.
- The viewer's presenter kept one position per layer, so of several parts of the overlay only the last was drawn. The notice for a window that is not live was therefore missing while the settings button was visible. Each draw now has its own position.
- `GraphicsCaptureItem.Closed` did not fire within 0.5 seconds of destroying the window, so the host checks the window itself.
