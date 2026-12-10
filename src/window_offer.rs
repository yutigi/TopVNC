//! The app windows a host offers its viewers, shared by the server and its
//! client sessions. See `specs/026-window-streaming/spec.md`.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use topvnc_rfb::{HostWindow, ServedWindow, window_list_message};

/// What a viewer asked the host to serve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceRequest {
    /// 0 for all displays, or a display number from 1 to
    /// [`crate::MAX_SERVED_DISPLAYS`]. Numbers may exceed the attached count
    /// when a display was unplugged meanwhile.
    Display(u8),
    /// The number of a window from the list. The window may be gone.
    Window(u32),
}

/// A window list as it is sent: the window count and the payload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WindowList {
    revision: u64,
    pub count: u16,
    pub body: Arc<[u8]>,
}

#[derive(Default)]
struct OfferState {
    /// The window served, or `None` inside while a display is. `None`
    /// outside while the host does not offer its windows.
    served: Option<Option<ServedWindow>>,
    list: WindowList,
    list_requested: bool,
}

/// Window titles can be private: sessions read the list only for a viewer
/// that logged in and asked for it.
#[derive(Default)]
pub(crate) struct WindowOffer(Mutex<OfferState>);

impl WindowOffer {
    /// No code panics while holding the lock, and the state is valid after
    /// every assignment, so a poisoned lock is still usable.
    fn state(&self) -> MutexGuard<'_, OfferState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns whether viewers must be told.
    pub fn set_served(&self, served: Option<ServedWindow>) -> bool {
        self.state().served.replace(served) != Some(served)
    }

    pub fn served(&self) -> Option<Option<ServedWindow>> {
        self.state().served
    }

    /// Publish a list for the sessions waiting for one.
    pub fn set_list(&self, windows: &[HostWindow]) {
        let (count, body) = window_list_message(windows);
        let mut state = self.state();
        state.list = WindowList {
            revision: state.list.revision + 1,
            count,
            body: body.into(),
        };
    }

    pub fn take_list_request(&self) -> bool {
        std::mem::take(&mut self.state().list_requested)
    }

    /// Ask the host for a list. Pass the result to
    /// [`WindowOffer::list_after`] to get the one it publishes next.
    pub fn request_list(&self) -> u64 {
        let mut state = self.state();
        state.list_requested = true;
        state.list.revision
    }

    /// The list, once it is newer than `revision`.
    pub fn list_after(&self, revision: u64) -> Option<WindowList> {
        let state = self.state();
        (state.list.revision > revision).then(|| state.list.clone())
    }
}
