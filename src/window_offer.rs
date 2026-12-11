//! The app windows a host offers its viewers, shared by the server and its
//! client sessions. See `specs/026-window-streaming/spec.md`.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use topvnc_rfb::{
    HostWindow, MAX_HOST_WINDOWS, MAX_WINDOW_PREVIEW_HEIGHT, MAX_WINDOW_PREVIEW_WIDTH,
    ServedWindow, window_list_message, window_preview_body,
};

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

/// A picture of one window as it is sent: its size and the payload. See
/// `specs/027-window-preview-cards/spec.md`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WindowPicture {
    revision: u64,
    pub id: u32,
    pub width: u16,
    pub height: u16,
    pub body: Arc<[u8]>,
}

#[derive(Default)]
struct OfferState {
    /// The window served, or `None` inside while a display is. `None`
    /// outside while the host does not offer its windows.
    served: Option<Option<ServedWindow>>,
    list: WindowList,
    list_requested: bool,
    /// The host makes pictures of its windows.
    pictures_offered: bool,
    /// Windows viewers asked for pictures of, oldest first, until the host
    /// takes them.
    picture_requests: Vec<u32>,
    /// The latest picture of each window, oldest first.
    pictures: Vec<WindowPicture>,
    picture_revision: u64,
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

    pub fn offer_pictures(&self) {
        self.state().pictures_offered = true;
    }

    pub fn pictures_offered(&self) -> bool {
        self.state().pictures_offered
    }

    /// Ask the host for a picture of window `id`. Pass the result to
    /// [`WindowOffer::picture_after`] to get the one it publishes next.
    /// The host keeps at most [`MAX_HOST_WINDOWS`] requests, the newest.
    pub fn request_picture(&self, id: u32) -> u64 {
        let mut state = self.state();
        if !state.picture_requests.contains(&id) {
            if state.picture_requests.len() >= MAX_HOST_WINDOWS {
                state.picture_requests.remove(0);
            }
            state.picture_requests.push(id);
        }
        state.picture_revision
    }

    pub fn take_picture_requests(&self) -> Vec<u32> {
        std::mem::take(&mut self.state().picture_requests)
    }

    /// Publish a picture of window `id` for the sessions waiting for one:
    /// a JPEG of `size`, or `None` when there is no picture of it.
    pub fn set_picture(
        &self,
        id: u32,
        picture: Option<((u16, u16), &[u8])>,
    ) -> std::io::Result<()> {
        let ((width, height), jpeg) = picture.unwrap_or(((0, 0), &[]));
        if (width == 0) != jpeg.is_empty()
            || width > MAX_WINDOW_PREVIEW_WIDTH
            || height > MAX_WINDOW_PREVIEW_HEIGHT
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid window picture size",
            ));
        }
        let body = window_preview_body(jpeg)?.into();
        let mut state = self.state();
        state.picture_revision += 1;
        let revision = state.picture_revision;
        state.pictures.retain(|picture| picture.id != id);
        if state.pictures.len() >= MAX_HOST_WINDOWS {
            state.pictures.remove(0);
        }
        state.pictures.push(WindowPicture {
            revision,
            id,
            width,
            height,
            body,
        });
        Ok(())
    }

    /// The picture of window `id`, once it is newer than `revision`.
    pub fn picture_after(&self, id: u32, revision: u64) -> Option<WindowPicture> {
        self.state()
            .pictures
            .iter()
            .find(|picture| picture.id == id && picture.revision > revision)
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_reach_the_sessions_that_asked_after_they_asked() {
        let offer = WindowOffer::default();
        assert!(!offer.pictures_offered());
        offer.offer_pictures();
        assert!(offer.pictures_offered());
        offer.set_picture(1, Some(((2, 1), &[9; 5]))).unwrap();
        // A picture from before the request is old.
        let asked = offer.request_picture(1);
        assert_eq!(offer.request_picture(1), asked);
        assert_eq!(offer.picture_after(1, asked), None);
        assert_eq!(offer.take_picture_requests(), [1]);
        assert!(offer.take_picture_requests().is_empty());
        offer.set_picture(1, None).unwrap();
        let picture = offer.picture_after(1, asked).unwrap();
        assert_eq!((picture.id, picture.width, picture.height), (1, 0, 0));
        assert_eq!(*picture.body, [0; 4]);
        assert_eq!(offer.picture_after(2, asked), None);
        offer.set_picture(1, Some(((2, 1), &[9; 5]))).unwrap();
        let picture = offer.picture_after(1, asked).unwrap();
        assert_eq!(*picture.body, [0, 0, 0, 5, 9, 9, 9, 9, 9]);
        for invalid in [
            Some(((0, 0), &[9][..])),
            Some(((2, 1), &[][..])),
            Some(((MAX_WINDOW_PREVIEW_WIDTH + 1, 1), &[9][..])),
            Some(((1, MAX_WINDOW_PREVIEW_HEIGHT + 1), &[9][..])),
        ] {
            assert!(offer.set_picture(1, invalid).is_err());
        }
    }

    #[test]
    fn requests_and_pictures_are_bounded() {
        let offer = WindowOffer::default();
        let count = MAX_HOST_WINDOWS as u32 + 3;
        for id in 1..=count {
            offer.request_picture(id);
            offer.set_picture(id, None).unwrap();
        }
        let requests = offer.take_picture_requests();
        assert_eq!(requests.len(), MAX_HOST_WINDOWS);
        // The newest requests are kept.
        assert_eq!(requests.last(), Some(&count));
        assert_eq!(requests[0], 4);
        assert_eq!(offer.picture_after(3, 0), None);
        assert!(offer.picture_after(4, 0).is_some());
    }
}
