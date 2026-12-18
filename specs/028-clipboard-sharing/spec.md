# Copy and paste between the viewer and the host

## Scope

Hosts already synced clipboard text, but only as Latin-1, and no viewer used it. This feature makes copied text usable on the other computer, in both directions, in every script.

This covers:

- **Protocol:** Unicode text through the Extended Clipboard pseudo-encoding, with Latin-1 as the fallback for older hosts, older viewers, and other VNC software.
- **Windows and macOS hosts:** publish and accept Unicode text, and share text between connected viewers.
- **Native viewer:** sync with this computer's clipboard, with a **CLIPBOARD** switch in F8.
- **Browser client:** sync with the browser's clipboard, with **Share clipboard** and **Send clipboard to host** in Settings.

Out of scope: files, pictures, and formatted text. Text longer than 1 MiB as UTF-8 is not sent.

## Decisions

| Question | Decision |
| --- | --- |
| Private or standard extension? | **Extended Clipboard** (`0xC0A1E5CE`), which TigerVNC and noVNC also use, so Unicode text can work with them too. |
| On by default? | **Yes**, with a switch in both viewers that is remembered. While it is off, no text is sent, asked for, or accepted. |
| When does the viewer send its text? | **Only while it has focus.** Text copied in other apps reaches the host once the viewer is focused, not before. |
| Whose text wins on connecting? | **The viewer's.** Text that was on the host before the viewer connected does not replace what the user has copied. |
| What if the host accepts only Latin-1? | The viewer sends **nothing** rather than text full of `?`. |

## Protocol

A CutText message with a negative length holds a 32-bit flags word and a body. Text is a zlib stream of a 32-bit size and NUL-terminated UTF-8 with `\r\n` line endings. The server announces its capabilities after the client advertises the encoding, and the client answers with its own.

- Text up to the other side's announced size is sent at once. Longer text is announced, and sent when asked for.
- An extended message is at most 1 MiB and 64 KiB long; longer ones end the session before they are buffered. Only a text's announced and checked size is inflated. Truncated and malformed messages end the session; text that is too long is ignored.
- The host ends the session on an extended message from a client that did not advertise the encoding.
- The host decodes text on the thread that reads input, so text arrives before the keys that paste it.
- Text a viewer sent goes to the other viewers, not back to it.
- Empty text means that something other than text was copied. Viewers keep the text they have.

## Native viewer

- A thread of its own uses the clipboard, so an app that holds the clipboard open never delays input or drawing.
- On Windows and macOS, the clipboard's change count is checked every 250 ms while the viewer has focus, and text is read only after a change. On Linux the clipboard is read when the viewer gains focus.
- On Linux, text copied on the host is served by TopVNC, so it may be gone once the session closes, unless a clipboard manager keeps it.

## Browser client

- **Ctrl + V**, **Cmd + V**, and **Shift + Insert** are held until the browser's paste event delivers the text, at most 150 ms. This needs no permission.
- Where the page already has permission to read the clipboard, text is also sent when the page gains focus. The page never asks on its own; **Send clipboard to host** does.
- Text copied on the host is written to the browser's clipboard. A browser that refuses gets it again at the next tap, key, or focus.

## Acceptance criteria

- [x] Scope and acceptance criteria are recorded here.
- [x] Unicode text with several lines crosses in both directions, and between two viewers of one host.
- [x] Text is not echoed to where it came from.
- [x] Older hosts and viewers keep working with Latin-1.
- [x] Lengths are limited and malformed messages rejected, with tests.
- [x] Both viewers can switch sharing off and remember it.
- [ ] Copy and paste is used by hand between two computers with the native viewer, on Windows, macOS, and Linux.
- [ ] Copy and paste is used by hand in Chrome, Firefox, and Safari, including on iPhone.

## Validation

Checked on one computer with Windows 11.

| What | How | Result |
| --- | --- | --- |
| Messages, limits, malformed messages, fallbacks | Automated tests in `topvnc-rfb` | Passed |
| Text between two viewers and a server over TCP, ahead of the key that pastes it | Automated test in `topvnc` | Passed |
| When the native viewer sends, receives, and stays quiet | Automated tests with a simulated clipboard | Passed |
| Browser session and page logic | Automated tests in `topvnc-web` and `web/tests` | Passed |
| Ctrl + V on the remote screen fires a paste event, and the text is sent before the key | Headless Chrome with a simulated session | Passed |
| macOS and Linux code | Clippy for both targets from Windows | No warnings; not run |
| Real system clipboards and live hosts | | Not run |
