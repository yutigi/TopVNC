//! Clipboard text between a viewer and a host, without any transport.
//!
//! RFB's own CutText messages carry Latin-1 only. Both sides of a TopVNC
//! session, and servers such as TigerVNC, also speak the Extended Clipboard
//! pseudo-encoding, which carries UTF-8: a CutText message with a negative
//! length holds a flags word and, for text, a zlib stream.
//!
//! Text is kept with `\n` line endings here; the wire format uses `\r\n` in
//! extended messages and `\n` in Latin-1 ones.

use crate::invalid;
use crate::protocol::{
    CLIENT_CUT_TEXT_MESSAGE, MAX_CLIPBOARD_TEXT_BYTES, MAX_EXTENDED_CUT_TEXT_BYTES,
    SERVER_CUT_TEXT_MESSAGE,
};
use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use std::borrow::Cow;
use std::io::{self, Read, Write};

const FORMAT_TEXT: u32 = 1;
const FORMATS: u32 = 0xffff;
const ACTION_CAPS: u32 = 1 << 24;
const ACTION_REQUEST: u32 = 1 << 25;
const ACTION_PEEK: u32 = 1 << 26;
const ACTION_NOTIFY: u32 = 1 << 27;
const ACTION_PROVIDE: u32 = 1 << 28;
/// The largest decoded text accepted: the largest text, with every line
/// ending two bytes long, and its terminator.
const MAX_WIRE_TEXT_BYTES: usize = 2 * MAX_CLIPBOARD_TEXT_BYTES + 1;

/// `text` with `\n` line endings, up to its first NUL.
pub fn normalize_text(text: &str) -> Cow<'_, str> {
    let text = text.split('\0').next().unwrap_or_default();
    if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// Normalized `text` with the `\r\n` line endings Windows apps expect.
pub fn windows_line_endings(text: &str) -> String {
    normalize_text(text).replace('\n', "\r\n")
}

/// The text of a Latin-1 CutText message.
pub fn latin1_text(bytes: &[u8]) -> String {
    let text = bytes
        .iter()
        .map(|byte| char::from(*byte))
        .collect::<String>();
    normalize_text(&text).into_owned()
}

/// What the other side accepts in extended messages.
#[derive(Clone, Copy, Debug)]
struct Peer {
    flags: u32,
    /// The longest text it takes without asking for it.
    unsolicited: usize,
}

/// One side's end of a session's clipboard. Methods append the messages to
/// send to `out`.
#[derive(Debug)]
pub struct ClipboardChannel {
    message_type: u8,
    /// Known once the other side may be sent extended messages.
    peer: Option<Peer>,
    /// Text announced but not sent, until the other side asks for it.
    offered: Option<String>,
}

impl ClipboardChannel {
    /// The viewer's end. It sends Latin-1 until the server announces
    /// extended messages.
    pub fn client() -> Self {
        Self::new(CLIENT_CUT_TEXT_MESSAGE)
    }

    /// The host's end. It sends Latin-1 until [`ClipboardChannel::announce`].
    pub fn server() -> Self {
        Self::new(SERVER_CUT_TEXT_MESSAGE)
    }

    fn new(message_type: u8) -> Self {
        Self {
            message_type,
            peer: None,
            offered: None,
        }
    }

    /// The client advertised the Extended Clipboard encoding: tell it what
    /// this server accepts. Until the client answers it is assumed to
    /// accept what the encoding requires of every client.
    pub fn announce(&mut self, out: &mut Vec<u8>) {
        if self.peer.is_none() {
            self.peer = Some(Peer {
                flags: FORMAT_TEXT | ACTION_REQUEST | ACTION_NOTIFY | ACTION_PROVIDE,
                unsolicited: MAX_WIRE_TEXT_BYTES,
            });
        }
        self.capabilities(out);
    }

    fn capabilities(&self, out: &mut Vec<u8>) {
        self.extended(
            ACTION_CAPS
                | ACTION_REQUEST
                | ACTION_PEEK
                | ACTION_NOTIFY
                | ACTION_PROVIDE
                | FORMAT_TEXT,
            &(MAX_CLIPBOARD_TEXT_BYTES as u32).to_be_bytes(),
            out,
        );
    }

    fn header(&self, length: i32, out: &mut Vec<u8>) {
        out.extend_from_slice(&[self.message_type, 0, 0, 0]);
        out.extend_from_slice(&length.to_be_bytes());
    }

    /// `body` is at most [`MAX_EXTENDED_CUT_TEXT_BYTES`] less the flags.
    fn extended(&self, flags: u32, body: &[u8], out: &mut Vec<u8>) {
        self.header(-((4 + body.len()) as i32), out);
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(body);
    }

    /// Send `text`, or announce it when the other side wants to ask first.
    /// Returns `false`, sending nothing, when it is too long or the other
    /// side accepts only Latin-1 and `exact` text would lose characters.
    /// Without `exact`, those characters become `?`.
    pub fn send(&mut self, text: &str, exact: bool, out: &mut Vec<u8>) -> io::Result<bool> {
        let text = normalize_text(text);
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return Ok(false);
        }
        self.offered = None;
        if let Some(peer) = self.peer.filter(|peer| peer.flags & FORMAT_TEXT != 0) {
            if text.is_empty() {
                if peer.flags & ACTION_NOTIFY != 0 {
                    self.extended(ACTION_NOTIFY, &[], out);
                }
                return Ok(true);
            }
            let wire_length = text.len() + text.matches('\n').count() + 1;
            if peer.flags & ACTION_PROVIDE != 0 && wire_length <= peer.unsolicited {
                return self.provide(&text, out);
            }
            if peer.flags & ACTION_NOTIFY != 0 {
                self.offered = Some(text.into_owned());
                self.extended(ACTION_NOTIFY | FORMAT_TEXT, &[], out);
                return Ok(true);
            }
        }
        if exact && text.chars().any(|character| u32::from(character) > 0xff) {
            return Ok(false);
        }
        let bytes = text
            .chars()
            .map(|character| u8::try_from(u32::from(character)).unwrap_or(b'?'))
            .collect::<Vec<_>>();
        self.header(bytes.len() as i32, out);
        out.extend_from_slice(&bytes);
        Ok(true)
    }

    fn provide(&self, text: &str, out: &mut Vec<u8>) -> io::Result<bool> {
        let mut wire = windows_line_endings(text).into_bytes();
        wire.push(0);
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&(wire.len() as u32).to_be_bytes())?;
        encoder.write_all(&wire)?;
        let body = encoder.finish()?;
        if 4 + body.len() > MAX_EXTENDED_CUT_TEXT_BYTES {
            return Ok(false);
        }
        self.extended(ACTION_PROVIDE | FORMAT_TEXT, &body, out);
        Ok(true)
    }

    /// Whether the extended message `body` announces capabilities.
    pub(crate) fn is_capabilities(body: &[u8]) -> bool {
        body.first().is_some_and(|flags| flags & 1 != 0)
    }

    /// Handle an extended message, `body` being everything after its length.
    /// Returns the text it carries. Text that is too long is ignored, and
    /// malformed messages are errors.
    pub fn receive(&mut self, body: &[u8], out: &mut Vec<u8>) -> io::Result<Option<String>> {
        let (flags, body) = body
            .split_first_chunk::<4>()
            .ok_or_else(|| invalid("extended clipboard message is too short"))?;
        let flags = u32::from_be_bytes(*flags);
        if flags & ACTION_CAPS != 0 {
            let formats = (flags & FORMATS).count_ones() as usize;
            if body.len() != 4 * formats {
                return Err(invalid("invalid clipboard capabilities"));
            }
            // Text is the lowest format bit, so its size comes first.
            let unsolicited = match body.first_chunk::<4>() {
                Some(size) if flags & FORMAT_TEXT != 0 => u32::from_be_bytes(*size) as usize,
                _ => 0,
            };
            self.peer = Some(Peer { flags, unsolicited });
            // A server announces first and the client answers.
            if self.message_type == CLIENT_CUT_TEXT_MESSAGE {
                self.capabilities(out);
            }
            return Ok(None);
        }
        let text = flags & FORMAT_TEXT != 0;
        if flags & ACTION_REQUEST != 0 {
            if text && let Some(offered) = &self.offered {
                self.provide(offered, out)?;
            }
        } else if flags & ACTION_PEEK != 0 {
            let formats = if self.offered.is_some() {
                FORMAT_TEXT
            } else {
                0
            };
            self.extended(ACTION_NOTIFY | formats, &[], out);
        } else if flags & ACTION_NOTIFY != 0 {
            if text {
                self.extended(ACTION_REQUEST | FORMAT_TEXT, &[], out);
            }
        } else if flags & ACTION_PROVIDE != 0 && text {
            return provided_text(body);
        }
        Ok(None)
    }
}

/// The text in the zlib stream of a provide message. Only its announced and
/// checked size is ever inflated.
fn provided_text(body: &[u8]) -> io::Result<Option<String>> {
    let malformed = |_| invalid("malformed clipboard text");
    let mut decoder = ZlibDecoder::new(body);
    let mut size = [0; 4];
    decoder.read_exact(&mut size).map_err(malformed)?;
    let size = u32::from_be_bytes(size) as usize;
    if size > MAX_WIRE_TEXT_BYTES {
        return Ok(None);
    }
    let mut text = Vec::new();
    decoder
        .take(size as u64)
        .read_to_end(&mut text)
        .map_err(malformed)?;
    if text.len() != size {
        return Err(invalid("malformed clipboard text"));
    }
    let text = String::from_utf8_lossy(&text);
    let text = normalize_text(&text);
    Ok((text.len() <= MAX_CLIPBOARD_TEXT_BYTES).then(|| text.into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const THAI: &str = "สวัสดี 😀\nline two";

    /// Split one extended message into its body.
    fn body(message: &[u8], message_type: u8) -> &[u8] {
        assert_eq!(&message[..4], [message_type, 0, 0, 0]);
        let length = i32::from_be_bytes(message[4..8].try_into().unwrap());
        assert_eq!(length.unsigned_abs() as usize, message.len() - 8);
        assert!(length < 0);
        &message[8..]
    }

    /// Both ends after the capabilities exchange.
    fn connected() -> (ClipboardChannel, ClipboardChannel) {
        let (mut client, mut server) = (ClipboardChannel::client(), ClipboardChannel::server());
        let (mut announced, mut answer) = (Vec::new(), Vec::new());
        server.announce(&mut announced);
        assert_eq!(
            client.receive(body(&announced, 3), &mut answer).unwrap(),
            None
        );
        let mut nothing = Vec::new();
        assert_eq!(
            server.receive(body(&answer, 6), &mut nothing).unwrap(),
            None
        );
        assert!(nothing.is_empty());
        (client, server)
    }

    #[test]
    fn unicode_text_crosses_both_ways() {
        let (mut client, mut server) = connected();
        let mut out = Vec::new();
        assert!(client.send(THAI, true, &mut out).unwrap());
        let text = server.receive(body(&out, 6), &mut Vec::new()).unwrap();
        assert_eq!(text.as_deref(), Some(THAI));
        out.clear();
        assert!(server.send("a\r\nb\rc", false, &mut out).unwrap());
        let text = client.receive(body(&out, 3), &mut Vec::new()).unwrap();
        assert_eq!(text.as_deref(), Some("a\nb\nc"));
    }

    #[test]
    fn provided_text_is_terminated_and_has_windows_line_endings() {
        let (client, _) = connected();
        let mut out = Vec::new();
        client.provide("a\nb", &mut out).unwrap();
        assert_eq!(out[8..12], (ACTION_PROVIDE | FORMAT_TEXT).to_be_bytes());
        let mut wire = Vec::new();
        ZlibDecoder::new(&out[12..]).read_to_end(&mut wire).unwrap();
        assert_eq!(wire, b"\0\0\0\x05a\r\nb\0");
    }

    #[test]
    fn latin1_is_used_until_extended_messages_are_announced() {
        let mut client = ClipboardChannel::client();
        let mut out = Vec::new();
        assert!(client.send("h\u{e9}\r\n", true, &mut out).unwrap());
        assert_eq!(out, [6, 0, 0, 0, 0, 0, 0, 3, b'h', 0xe9, b'\n']);
        out.clear();
        // A viewer does not replace the host's clipboard with "???".
        assert!(!client.send(THAI, true, &mut out).unwrap());
        assert!(out.is_empty());
        assert!(
            ClipboardChannel::server()
                .send("ก!", false, &mut out)
                .unwrap()
        );
        assert_eq!(out, [3, 0, 0, 0, 0, 0, 0, 2, b'?', b'!']);
        assert_eq!(latin1_text(&[b'h', 0xe9, b'\r', b'\n']), "h\u{e9}\n");
    }

    #[test]
    fn text_over_the_peers_limit_is_announced_and_sent_on_request() {
        let (mut client, mut server) = connected();
        client.peer = Some(Peer {
            unsolicited: 4,
            ..client.peer.unwrap()
        });
        let (mut notify, mut request, mut provide) = (Vec::new(), Vec::new(), Vec::new());
        assert!(client.send(THAI, true, &mut notify).unwrap());
        assert_eq!(
            server.receive(body(&notify, 6), &mut request).unwrap(),
            None
        );
        assert_eq!(
            client.receive(body(&request, 3), &mut provide).unwrap(),
            None
        );
        let text = server.receive(body(&provide, 6), &mut Vec::new()).unwrap();
        assert_eq!(text.as_deref(), Some(THAI));
        // Nothing was announced by the server, so a request gets no answer.
        let mut out = Vec::new();
        server
            .receive(&(ACTION_REQUEST | FORMAT_TEXT).to_be_bytes(), &mut out)
            .unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn the_longest_text_is_accepted_and_longer_text_is_not_sent() {
        let (mut client, mut server) = connected();
        for text in ["\n", "x"] {
            let text = text.repeat(MAX_CLIPBOARD_TEXT_BYTES);
            let (mut sent, mut request, mut provide) = (Vec::new(), Vec::new(), Vec::new());
            assert!(client.send(&text, true, &mut sent).unwrap());
            assert!(
                server
                    .receive(body(&sent, 6), &mut request)
                    .unwrap()
                    .is_none()
            );
            client.receive(body(&request, 3), &mut provide).unwrap();
            let received = server.receive(body(&provide, 6), &mut Vec::new()).unwrap();
            assert!(received == Some(text));
        }
        let mut out = Vec::new();
        let long = "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1);
        assert!(!client.send(&long, true, &mut out).unwrap());
        assert!(out.is_empty());
    }

    #[test]
    fn malformed_messages_are_errors_and_oversized_text_is_ignored() {
        let provide = |content: &[u8]| {
            let mut encoder = ZlibEncoder::new(
                (ACTION_PROVIDE | FORMAT_TEXT).to_be_bytes().to_vec(),
                Compression::fast(),
            );
            encoder.write_all(content).unwrap();
            encoder.finish().unwrap()
        };
        let mut channel = ClipboardChannel::server();
        let mut receive = |body: &[u8]| channel.receive(body, &mut Vec::new());
        for malformed in [
            vec![],
            vec![0; 3],
            // Capabilities without the size of their only format.
            (ACTION_CAPS | FORMAT_TEXT).to_be_bytes().to_vec(),
            // Not zlib data, and text shorter than announced.
            [&(ACTION_PROVIDE | FORMAT_TEXT).to_be_bytes()[..], b"junk"].concat(),
            provide(&[0, 0]),
            provide(&[0, 0, 0, 9, b'x']),
        ] {
            assert_eq!(
                receive(&malformed).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        assert_eq!(receive(&provide(&[0xff; 64])).unwrap(), None);
        // Other formats and unknown actions are ignored.
        assert_eq!(receive(&(ACTION_PROVIDE | 2).to_be_bytes()).unwrap(), None);
        assert_eq!(receive(&[0x80, 0, 0, 1]).unwrap(), None);
    }
}
