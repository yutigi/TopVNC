# TopVNC's own virtual microphone

Follows [spec 030](../030-audio-forwarding/spec.md), where the host needs a virtual audio cable that the user installs. Tracks [issue 43](https://github.com/yutigi/TopVNC/issues/43).

## Scope

TopVNC brings its own microphone for the host, called **TopVNC Microphone**, on Windows and macOS. The user installs and removes it from TopVNC and needs nothing else.

| Step | Content | Status |
| --- | --- | --- |
| 1 | This spec | Done |
| 2 | Windows driver, and the host playing microphones into it | Written and built; not loaded yet |
| 3 | Install and remove from the TopVNC window and command line | Not started |
| 4 | macOS plug-in, and sound and microphone on a macOS host | Not started |
| 5 | Signing for release | Needs accounts, see below |

## Decisions

| Question | Decision |
| --- | --- |
| Why a driver? | Apps list only microphones that the system knows. On Windows those come from a kernel driver. On macOS they can come from a Core Audio plug-in, which is not a kernel driver. |
| What does Windows see? | One microphone, 16-bit mono at 48 kHz, and no extra speaker. A cable has a playback side that can become the default output, so that viewers hear themselves; this cannot. |
| How does TopVNC write to it? | A property on the driver's topology filter, found by a private device interface. The driver has no other entry points of its own. |
| Which is used? | The driver when it is installed, or else a virtual cable as before. |
| Whose code? | Written for TopVNC on Microsoft's PortCls, with parts derived from its Simple Audio Sample (MS-PL). BlackHole was not used, because it is GPL-3. |
| Which Windows? | x64, version 2004 (build 19041) or later. ARM64 can follow. |

## Windows driver interface

Property set and device interface: `{15B6A9D4-3C0E-4B57-9A41-7E2D5C81F06B}`.

| Property | Direction | Value |
| --- | --- | --- |
| 0, version | get | 32-bit number, 1 |
| 1, samples | set | 1 to 960 samples, 16-bit mono at 48 kHz |

- Any other length is refused before samples are read. KS copies the caller's buffer first, so it cannot change during the call.
- The driver allocates nothing per write. It keeps at most 60 ms and drops the oldest first.
- A recording starts empty, plays once 20 ms has arrived, and is silent when samples run out.
- The host writes 10 ms at a time. The host and driver use the same system clock, so they do not drift apart. A write that is more than 20 ms late is not made up for.

## Security

- **Kernel code:** a fault stops the whole computer. The driver is therefore small, handles one format and one stream, and keeps buffering and timing in plain code with ordinary tests.
- **Who can write samples:** every program on the host, as with a virtual cable. Such a program can make the microphone say something, but cannot listen through it.
- **Who can record:** apps that Windows allows to use the microphone. The viewer's microphone is still off at the start of every session.
- **Installing:** will always need administrator approval on the host. TopVNC must never turn on test signing or trust a test certificate on a user's computer.

## Signing

| System | Needed |
| --- | --- |
| Windows | An EV certificate and a Microsoft Hardware Developer Program account, then Microsoft's signature on the driver. Whether attestation is enough for release, or certification tests are required, must be confirmed with Microsoft. |
| macOS | An Apple Developer account, for a Developer ID signature and notarization |

Until then, the driver loads only in Windows' test signing mode, and it is not offered to users.

## Acceptance criteria

- [x] Scope, interface and security are recorded here.
- [x] The Windows driver builds without warnings, and passes code analysis and `infverif /w`.
- [x] Buffering, timing, and the values shared by the driver and TopVNC have automated tests.
- [ ] The driver installs, records what TopVNC writes, and is removed in a VM, with Driver Verifier on.
- [ ] It survives sleep, a restart, and removal while an app records.
- [ ] Discord, Slack, and Microsoft Teams on the host use it in a call.
- [ ] The host service, which runs as SYSTEM, can write to it.
- [ ] Added microphone delay is measured.
- [ ] TopVNC installs and removes it with one administrator approval.
- [ ] CI builds the driver.
- [ ] Release packages are signed by Microsoft.
- [ ] The macOS plug-in and macOS host audio work on a Mac.

## Validation

| What | How | Result |
| --- | --- | --- |
| Buffering and timing: order, silence, dropping the oldest, an hour without losing a sample, pauses, stalls | `tests/tests.cpp`, run by `build.ps1` | Passed |
| Driver and package | `build.ps1 -Analyze`: `/W4 /WX`, code analysis, `infverif /w`, Inf2Cat | Passed |
| Pacing, finding the device, shared values | Automated tests in `src/virtual_microphone.rs` | Passed |
| Recording what is written | `what_is_written_is_recorded`, by hand in a VM | Not run |
