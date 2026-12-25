# Host sound and microphone forwarding

Tracks [issue 43](https://github.com/yutigi/TopVNC/issues/43).

## Scope

A viewer can hear the host's sound, and can lend its microphone to apps on the host, such as Discord, Slack, and Microsoft Teams. Host sound is on by default. The microphone is off until the user turns it on.

This first part covers:

- **Protocol:** a private capability, `TVNA`, with sound in both directions.
- **Windows host:** captures what the default output device plays, and plays the viewer's microphone into a virtual audio cable.
- **Native viewer:** **AUDIO** and **MIC** switches in F8, which say why when the host does not offer one, and a **MIC LIVE** badge.

Not in this part: the macOS host and the browser client. They offer no sound, and everything else in a session works as before.

## Decisions

| Question | Decision |
| --- | --- |
| On by default? | **Host sound: yes. Microphone: no.** This replaces the off-by-default sound and the first-connection prompt that issue 43 asked for. While something is off, it is not captured, encoded, buffered, or sent. |
| Who is offered sound? | Only viewers that logged in with a **password**, like app windows. |
| What is remembered? | Host audio that the user turned **off**, per host and port. The microphone is off at the start of every session, including after a reconnect. |
| Codec? | **IMA ADPCM** at 48 kHz in 10 ms blocks: about 390 kbit/s for stereo sound and 195 kbit/s for a mono microphone. It adds no delay and no native library. Opus would need about a quarter of that and can be added later as another capability. |
| How do apps on the host see the microphone? | Through a **virtual audio cable** that the user installs. Windows accepts new input devices only from a signed driver, which TopVNC does not have. [Spec 031](../031-virtual-microphone/spec.md) adds TopVNC's own, which is not released yet. |
| What if two viewers share a microphone? | They are mixed. |

## Protocol

The viewer advertises `TVNA` (`0x54564E41`). The host answers with a payload-free rectangle in that encoding: `x` holds what it offers (1 for sound, 2 for a microphone), and the other fields are 0. It sends another one when that changes.

Message type 176 is then used in both directions: the type, an operation, a 16-bit body length, and the body.

| Operation | Direction | Body |
| --- | --- | --- |
| 0, select | viewer to host | 1 byte: what the viewer turned on, with the bits above |
| 1, sound | host to viewer | 486 bytes: 10 ms of stereo |
| 2, microphone | viewer to host | 243 bytes: 10 ms of mono |

- A block holds, for each channel, a 16-bit sample, a step index, and 240 bytes of ADPCM. Each block decodes on its own, so dropping one does not damage the next.
- Any other length, operation, selection bit, or step index ends the session before the body is buffered.
- The host ends the session on an audio message from a client that did not advertise the encoding or did not log in with a password.
- Blocks that arrive for something that is off are dropped, since they may have been on their way when it was turned off.

## Buffers

- The host keeps at most 100 ms of sound per viewer. When a viewer's link falls behind, the oldest sound is dropped.
- Each receiver starts playing with 30 ms buffered and keeps at most 120 ms.
- Sound is sent between framebuffer updates, never inside one. An update that takes longer than about 100 ms to send causes a gap in the sound.

## Limits by operating system

| System | Limits |
| --- | --- |
| Windows host | The microphone needs a virtual audio cable, such as VB-CABLE. Apps on the host then select its output side, such as **CABLE Output**, as their microphone. While the cable is the host's default output device, no microphone is offered, because the viewer would hear itself. |
| macOS host | No sound or microphone yet. |
| Windows viewer | Microphone access for desktop apps must be on in Windows privacy settings. |
| macOS viewer | macOS asks for microphone access on behalf of the app that started TopVNC, such as Terminal. While it is refused, the microphone sends silence. |
| Linux viewer | Needs ALSA, or its PipeWire or PulseAudio plug-in. |
| Browser client | No sound or microphone yet. |

There is no echo cancellation. On a call, use headphones, so that the microphone does not pick up the host's sound.

## Acceptance criteria

- [x] Scope and acceptance criteria are recorded here.
- [x] Nothing is captured, encoded, buffered, or sent while audio is off.
- [ ] In a live session, host audio starts on its own, and stays off for a host once turned off.
- [x] Host audio and the microphone have their own switches; host audio never turns on the microphone.
- [ ] In a live session, a live microphone is always shown, and is off after a reconnect.
- [ ] Turning audio off releases the devices without ending the session.
- [x] Hosts and viewers without audio keep working with ones that have it.
- [x] Lengths and values are checked, with tests for malformed messages.
- [ ] The forwarded microphone is selectable on a Windows host with a virtual cable.
- [ ] Two-way calls are made in Discord, Slack, and Microsoft Teams.
- [ ] Audio is shown not to slow down video or input, on normal and constrained networks. See [Measurements](#measurements): video is measured, with an open question, and input is not.
- [ ] macOS host.
- [ ] Browser client.

## Validation

Checked on one computer with Windows 11.

| What | How | Result |
| --- | --- | --- |
| Codec, messages, limits, malformed messages, buffers | Automated tests in `topvnc-rfb` | Passed |
| Offers, opting in and out, mixing, a viewer that leaves with its microphone on, viewers without audio or a password | Automated tests in `topvnc`, partly over TCP | Passed |
| Sample rates and channel layouts, the default and remembered choice, layout of the badge and switches | Automated tests in `topvnc` | Passed |
| A viewer hears a real output device through the Windows host's code, only while sound is on | `a_viewer_hears_this_computer_only_while_sound_is_on`, run by hand | Passed |
| The viewer's own speakers and microphone in a live session | | Not run |
| A virtual audio cable, and calls in Discord, Slack, and Teams | | Not run |
| The host service, whose agent runs as SYSTEM | | Not run |
| macOS and Linux viewers | | Not compiled or run |

## Measurements

`latency_bench --mode tight6-push --seconds 5`, with and without `--audio`, which sends sound and a microphone at once: 1920x1080 published at 60 fps, 2 ms one-way delay, from publishing a frame to having decoded it. Input, capture, and display are not included.

| Link | Audio | Runs | Frames per second | Mean latency | 95th percentile |
| --- | --- | --- | --- | --- | --- |
| 20 Mbit/s | off | 2 | 8.8 | 122 ms | 129 ms |
| 20 Mbit/s | on | 2 | 8.6 to 8.8 | 120 to 123 ms | 128 to 129 ms |
| 100 Mbit/s | off | 7 | 31.6 to 33.8 | 38 to 40 ms | 46 to 53 ms |
| 100 Mbit/s | on | 7 | 33.2 to 45.0 | 38 to 57 ms | 46 to 78 ms |

- At 100 Mbit/s, five of seven runs with audio match those without. Two were worse, with a 95th percentile of 66 and 78 ms; one of them also had a mean of 57 ms, at 45 frames per second. No run without audio did this. The cause is not known, so this does not show that audio leaves video latency alone.
- At 20 Mbit/s, one update takes about 115 ms, and sound waited up to 118 ms. That is longer than the receiver's 30 ms start buffer, so sound has gaps on a link that video saturates like this. At 100 Mbit/s, the longest wait was 35 to 43 ms in the two runs that recorded it.
