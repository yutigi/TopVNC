//! Keeps this computer's clipboard and the host's in step during a viewer
//! session. All clipboard access is on one thread of its own: another app
//! holding the clipboard open must not delay input or drawing.

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;
use topvnc::InputWriter;

/// How often the clipboard is checked while the viewer has focus, for text
/// copied without leaving it, such as by a clipboard manager.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

enum Event {
    /// Whether the viewer has focus. Local text is sent only while it does.
    Focused(bool),
    Shared(bool),
    /// The host copied this text.
    Received(String),
    /// The session ended.
    Stop,
}

/// This computer's clipboard.
trait LocalClipboard {
    /// Changes whenever any app writes the clipboard, or `None` where only
    /// reading it would tell.
    fn revision(&self) -> Option<u64>;
    fn read(&mut self) -> Result<String, String>;
    fn write(&mut self, text: &str) -> Result<(), String>;
}

/// Shares the clipboard until it is dropped.
pub struct ClipboardSync {
    events: Sender<Event>,
}

impl ClipboardSync {
    pub fn start(writer: &InputWriter, shared: bool, focused: bool) -> std::io::Result<Self> {
        writer.set_clipboard_shared(shared)?;
        let (events, receiver) = mpsc::channel();
        let received = events.clone();
        writer.on_clipboard(move |text| {
            let _ = received.send(Event::Received(text));
        })?;
        let _ = events.send(Event::Focused(focused));
        let writer = writer.clone();
        thread::Builder::new()
            .name("topvnc-clipboard".into())
            .spawn(move || {
                let clipboard = match system::Clipboard::open() {
                    Ok(clipboard) => clipboard,
                    Err(error) => {
                        eprintln!("The clipboard is not shared with the host: {error}");
                        return;
                    }
                };
                let mut sync = Sync {
                    clipboard,
                    shared,
                    focused: false,
                    revision: None,
                    seen: None,
                };
                let send = |text: &str| writer.send_clipboard(text);
                loop {
                    let event = match receiver.recv_timeout(POLL_INTERVAL) {
                        Ok(Event::Shared(shared)) => {
                            if writer.set_clipboard_shared(shared).is_err() {
                                return;
                            }
                            Some(Event::Shared(shared))
                        }
                        Ok(Event::Stop) => return,
                        Ok(event) => Some(event),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => return,
                    };
                    // The session ended.
                    if sync.handle(event, &send).is_err() {
                        return;
                    }
                }
            })?;
        Ok(Self { events })
    }

    pub fn set_focused(&self, focused: bool) {
        let _ = self.events.send(Event::Focused(focused));
    }

    pub fn set_shared(&self, shared: bool) {
        let _ = self.events.send(Event::Shared(shared));
    }
}

impl Drop for ClipboardSync {
    fn drop(&mut self) {
        // The session's writer also holds a sender, so closing this one
        // would not end the thread.
        let _ = self.events.send(Event::Stop);
    }
}

struct Sync<C> {
    clipboard: C,
    shared: bool,
    focused: bool,
    /// The clipboard revision last looked at.
    revision: Option<u64>,
    /// The local text last sent, or last received from the host.
    seen: Option<String>,
}

impl<C: LocalClipboard> Sync<C> {
    /// Handle `event`, or look for a local change when there is none.
    fn handle(
        &mut self,
        event: Option<Event>,
        send: &impl Fn(&str) -> std::io::Result<bool>,
    ) -> std::io::Result<()> {
        match event {
            Some(Event::Focused(focused)) => {
                self.focused = focused;
                self.check(true, send)
            }
            Some(Event::Shared(shared)) => {
                self.shared = shared;
                self.seen = None;
                self.revision = None;
                self.check(true, send)
            }
            Some(Event::Received(text)) => {
                if self.shared {
                    match self.clipboard.write(&text) {
                        Ok(()) => {
                            self.revision = self.clipboard.revision();
                            self.seen = Some(text);
                        }
                        Err(error) => eprintln!("Could not copy the host's text: {error}"),
                    }
                }
                Ok(())
            }
            Some(Event::Stop) => Ok(()),
            None => self.check(false, send),
        }
    }

    /// Send the local text if it changed. Without a revision to compare,
    /// the clipboard is read only when `asked`.
    fn check(
        &mut self,
        asked: bool,
        send: &impl Fn(&str) -> std::io::Result<bool>,
    ) -> std::io::Result<()> {
        if !self.shared || !self.focused {
            return Ok(());
        }
        let revision = self.clipboard.revision();
        if revision.map_or(!asked, |revision| self.revision == Some(revision)) {
            return Ok(());
        }
        let text = match self.clipboard.read() {
            Ok(text) => text,
            Err(error) => {
                // Tried again at the next check: the revision is not kept.
                if asked {
                    eprintln!("Could not read the clipboard: {error}");
                }
                return Ok(());
            }
        };
        self.revision = revision;
        if text.is_empty() || self.seen.as_ref() == Some(&text) {
            return Ok(());
        }
        if !send(&text)? {
            eprintln!(
                "The copied text was not sent: it is longer than 1 MiB, or this host accepts only Latin-1 text"
            );
        }
        self.seen = Some(text);
        Ok(())
    }
}

#[cfg(windows)]
mod system {
    use crate::windows_server;

    pub struct Clipboard;

    impl Clipboard {
        pub fn open() -> Result<Self, String> {
            Ok(Self)
        }
    }

    impl super::LocalClipboard for Clipboard {
        fn revision(&self) -> Option<u64> {
            Some(windows_server::clipboard_revision())
        }

        fn read(&mut self) -> Result<String, String> {
            windows_server::read_clipboard_text()
        }

        fn write(&mut self, text: &str) -> Result<(), String> {
            windows_server::copy_text(text)
        }
    }
}

#[cfg(target_os = "macos")]
mod system {
    use crate::macos_server;

    pub struct Clipboard;

    impl Clipboard {
        pub fn open() -> Result<Self, String> {
            Ok(Self)
        }
    }

    impl super::LocalClipboard for Clipboard {
        fn revision(&self) -> Option<u64> {
            Some(macos_server::clipboard_revision())
        }

        fn read(&mut self) -> Result<String, String> {
            macos_server::read_clipboard_text()
        }

        fn write(&mut self, text: &str) -> Result<(), String> {
            macos_server::copy_text(text)
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod system {
    /// Text written here is served to other apps by this process, so it
    /// lasts as long as the session.
    pub struct Clipboard(arboard::Clipboard);

    impl Clipboard {
        pub fn open() -> Result<Self, String> {
            arboard::Clipboard::new()
                .map(Self)
                .map_err(|error| error.to_string())
        }
    }

    impl super::LocalClipboard for Clipboard {
        fn revision(&self) -> Option<u64> {
            None
        }

        fn read(&mut self) -> Result<String, String> {
            match self.0.get_text() {
                Ok(text) => Ok(topvnc::normalize_text(&text).into_owned()),
                // Empty, or not text.
                Err(arboard::Error::ContentNotAvailable) => Ok(String::new()),
                Err(error) => Err(error.to_string()),
            }
        }

        fn write(&mut self, text: &str) -> Result<(), String> {
            self.0.set_text(text).map_err(|error| error.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Fake {
        text: String,
        revision: u64,
        reads: usize,
        no_revisions: bool,
    }

    impl Fake {
        fn copy(&mut self, text: &str) {
            self.text = text.into();
            self.revision += 1;
        }
    }

    impl LocalClipboard for Fake {
        fn revision(&self) -> Option<u64> {
            (!self.no_revisions).then_some(self.revision)
        }

        fn read(&mut self) -> Result<String, String> {
            self.reads += 1;
            Ok(self.text.clone())
        }

        fn write(&mut self, text: &str) -> Result<(), String> {
            self.copy(text);
            Ok(())
        }
    }

    fn sync() -> Sync<Fake> {
        Sync {
            clipboard: Fake::default(),
            shared: true,
            focused: false,
            revision: None,
            seen: None,
        }
    }

    #[test]
    fn local_text_is_sent_once_and_only_while_focused() {
        let sent = RefCell::new(Vec::new());
        let send = |text: &str| {
            sent.borrow_mut().push(text.to_owned());
            Ok(true)
        };
        let mut sync = sync();
        sync.clipboard.copy("one");
        sync.handle(None, &send).unwrap();
        assert_eq!(sync.clipboard.reads, 0);
        sync.handle(Some(Event::Focused(true)), &send).unwrap();
        sync.handle(None, &send).unwrap();
        assert_eq!((sync.clipboard.reads, sent.borrow().len()), (1, 1));
        // Copied while the viewer has focus, as by a clipboard manager.
        sync.clipboard.copy("two");
        sync.handle(None, &send).unwrap();
        assert_eq!(*sent.borrow(), ["one", "two"]);
    }

    #[test]
    fn the_hosts_text_is_written_here_and_not_sent_back() {
        let send = |_: &str| -> std::io::Result<bool> { panic!("sent back") };
        for no_revisions in [false, true] {
            let mut sync = sync();
            sync.clipboard.no_revisions = no_revisions;
            sync.handle(Some(Event::Received("host".into())), &send)
                .unwrap();
            assert_eq!(sync.clipboard.text, "host");
            sync.handle(Some(Event::Focused(true)), &send).unwrap();
            sync.handle(None, &send).unwrap();
        }
    }

    #[test]
    fn nothing_crosses_while_sharing_is_off() {
        let sent = RefCell::new(Vec::new());
        let send = |text: &str| {
            sent.borrow_mut().push(text.to_owned());
            Ok(true)
        };
        let mut sync = sync();
        sync.handle(Some(Event::Shared(false)), &send).unwrap();
        sync.clipboard.copy("private");
        sync.handle(Some(Event::Focused(true)), &send).unwrap();
        sync.handle(Some(Event::Received("host".into())), &send)
            .unwrap();
        assert_eq!(sync.clipboard.text, "private");
        assert!(sent.borrow().is_empty());
        sync.handle(Some(Event::Shared(true)), &send).unwrap();
        assert_eq!(*sent.borrow(), ["private"]);
    }
}
