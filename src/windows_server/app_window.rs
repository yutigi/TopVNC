//! One app window on Windows: listing the open ones, capturing the one
//! viewers chose with Windows.Graphics.Capture, and telling whether input
//! would reach it. See `specs/026-window-streaming/spec.md`.

use super::{
    AttachedOutput, CaptureShared, FIRST_FRAME_TIMEOUT, FRAME_TIMEOUT, MAX_PENDING_RECTS,
    MAX_REGION_COPIES, MappedTexture, enable_thread_dpi_awareness, graphics_secure_desktop,
    mapped_surface, mouse_input, process_file_name, secure_desktop_shown, send_inputs,
    staging_texture,
};
use crate::app_windows::{OpenWindow, ResizePacer};
use crate::desktop_host::{
    CaptureSurface, DesktopImage, Rect, Rotation, validate_capture_dimensions,
};
use std::error::Error;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once, PoisonError};
use std::thread;
use std::time::{Duration, Instant};
use topvnc::{Framebuffer, WindowState};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureDirtyRegionMode,
    GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIAdapter1, IDXGIDevice};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::Interface;
use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows_sys::Win32::System::Com::CoIncrementMTAUsage;
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GA_ROOT, GUITHREADINFO, GW_OWNER, GWL_EXSTYLE, GetAncestor,
    GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetLastActivePopup, GetShellWindow,
    GetWindow, GetWindowLongW, GetWindowThreadProcessId, InternalGetWindowText, IsIconic, IsWindow,
    IsWindowVisible, SW_RESTORE, SW_SHOWNOACTIVATE, SetForegroundWindow, ShowWindowAsync,
    WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WindowFromPoint,
};

/// How often the window's menus and other pop-ups are looked for.
const POPUP_INTERVAL: Duration = Duration::from_millis(33);
/// Pop-ups drawn over the window at once.
const MAX_POPUPS: usize = 8;
/// Owners followed from a pop-up to its window.
const MAX_OWNERS: usize = 16;
/// How long a window may take to come to the front or to be restored.
const ACTIVATION_TIMEOUT: Duration = Duration::from_millis(250);
const RESTORE_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a window may take to deliver the picture viewers choose from.
const PICTURE_TIMEOUT: Duration = Duration::from_millis(500);
/// Classic menus.
const MENU_CLASS: &str = "#32768";
/// Other pop-ups that Windows creates without an owner: the lists of
/// drop-down boxes and address suggestions.
const LIST_CLASSES: [&str; 2] = ["ComboLBox", "Auto-Suggest Dropdown"];

/// Tests show windows without taking the focus from whoever uses the
/// computer.
#[cfg(test)]
static LEAVE_FOCUS: AtomicBool = AtomicBool::new(false);

/// Keep the Windows Runtime loaded while this process runs. Otherwise it is
/// unloaded whenever the last thread using it ends, and the next capture
/// crashes: the `windows` crate keeps pointers to its classes.
fn keep_runtime_loaded() {
    static LOADED: Once = Once::new();
    LOADED.call_once(|| {
        let mut usage = std::ptr::null_mut();
        // On failure, capture reports its own error.
        unsafe { CoIncrementMTAUsage(&mut usage) };
    });
}

/// Whether Windows can capture single windows here.
pub fn supported() -> bool {
    keep_runtime_loaded();
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

/// Identifies a window. Windows reuses handles, so its process counts too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowKey {
    window: isize,
    process: u32,
}

impl WindowKey {
    pub fn new(window: HWND) -> Option<Self> {
        let (_, process) = thread_and_process(window)?;
        Some(Self {
            window: window as isize,
            process,
        })
    }

    fn hwnd(self) -> HWND {
        self.window as HWND
    }

    /// Whether the window can be seen, apart from what covers it.
    pub fn state(self) -> WindowState {
        if unsafe { IsWindow(self.hwnd()) } == 0 || Self::new(self.hwnd()) != Some(self) {
            WindowState::Closed
        } else if minimized(self.hwnd()) || !shown(self.hwnd()) {
            WindowState::Hidden
        } else {
            WindowState::Live
        }
    }

    /// Where the window is on the desktop, in physical pixels, while it can
    /// be seen. Its picture covers exactly this area.
    pub fn live_area(self) -> Option<Rect> {
        if self.state() != WindowState::Live {
            return None;
        }
        frame_area(self.hwnd())
    }

    /// Whether `window`, such as a menu or a dialog, belongs to this one.
    fn owns(self, window: HWND) -> bool {
        let mut current = unsafe { GetAncestor(window, GA_ROOT) };
        for _ in 0..MAX_OWNERS {
            if current.is_null() {
                return false;
            }
            if current == self.hwnd() {
                return true;
            }
            let owner = match unsafe { GetWindow(current, GW_OWNER) } {
                owner if owner.is_null() => unowned_popup_host(current),
                owner => owner,
            };
            current = unsafe { GetAncestor(owner, GA_ROOT) };
        }
        false
    }

    /// Whether key presses reach this window or a dialog of it.
    pub fn is_in_front(self) -> bool {
        self.owns(unsafe { GetForegroundWindow() })
    }

    /// Whether a click at the desktop point reaches this window or a menu or
    /// dialog of it.
    fn is_at(self, (x, y): (i32, i32)) -> bool {
        self.owns(unsafe { WindowFromPoint(POINT { x, y }) })
    }

    /// Make sure key presses reach this window, bringing it to the front if
    /// another one is there.
    pub fn admit_keys(self) -> bool {
        self.is_in_front() || self.bring_to_front(|| true)
    }

    /// Make sure a button press or wheel step at the desktop point reaches
    /// this window. Windows can send wheel steps to the window in front
    /// instead of the one under the pointer, so both must be this one.
    pub fn admit_pointer(self, point: (i32, i32), wheel: bool) -> bool {
        (self.is_at(point) && (!wheel || self.is_in_front()))
            || self.bring_to_front(|| self.is_at(point))
    }

    /// Returns whether the window came to the front and `reached` then
    /// holds.
    fn bring_to_front(self, reached: impl Fn() -> bool) -> bool {
        // A modal dialog takes the input of its window.
        let popup = unsafe { GetLastActivePopup(self.hwnd()) };
        let window = if popup.is_null() || unsafe { IsWindowVisible(popup) } == 0 {
            self.hwnd()
        } else {
            popup
        };
        // Windows lets only the process that made the last input change the
        // window in front. This input does nothing else.
        let _ = send_inputs(&[mouse_input(0, 0, 0, 0)]);
        unsafe { SetForegroundWindow(window) };
        let deadline = Instant::now() + ACTIVATION_TIMEOUT;
        loop {
            if self.is_in_front() && reached() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Show the window a viewer chose, as clicking it in the taskbar would.
    /// A covered window is captured too, so one that Windows keeps behind
    /// others is fine; input tries again.
    pub fn show(self) {
        #[cfg(not(test))]
        let activate = true;
        #[cfg(test)]
        let activate = !LEAVE_FOCUS.load(Ordering::Acquire);
        if minimized(self.hwnd()) {
            let command = if activate {
                SW_RESTORE
            } else {
                SW_SHOWNOACTIVATE
            };
            unsafe { ShowWindowAsync(self.hwnd(), command) };
            let deadline = Instant::now() + RESTORE_TIMEOUT;
            while self.state() == WindowState::Hidden && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
        }
        if activate && !self.is_in_front() {
            self.bring_to_front(|| true);
        }
    }
}

/// The app windows a user would look for in the taskbar, and dialogs with a
/// title, frontmost first.
pub fn open_windows() -> Vec<OpenWindow<WindowKey>> {
    let shell = unsafe { GetShellWindow() };
    let mut open = Vec::new();
    for window in top_level_windows() {
        let style = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32;
        let helper = style & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) != 0;
        if window == shell || !shown(window) || (helper && style & WS_EX_APPWINDOW == 0) {
            continue;
        }
        let title = window_text(window);
        let minimized = minimized(window);
        if title.trim().is_empty() || (!minimized && frame_area(window).is_none()) {
            continue;
        }
        if let Some(key) = WindowKey::new(window) {
            open.push(OpenWindow {
                key,
                app: app_name(key),
                title,
                minimized,
            });
        }
    }
    open
}

/// The name of the program a window belongs to, such as `notepad`.
fn app_name(key: WindowKey) -> String {
    let mut process = key.process;
    // Store apps show their window inside one of a shared Windows process.
    if class_name(key.hwnd()) == "ApplicationFrameWindow" {
        process = enumerate(|callback, data| unsafe {
            EnumChildWindows(key.hwnd(), callback, data);
        })
        .into_iter()
        .filter_map(|child| thread_and_process(child).map(|(_, process)| process))
        .find(|child| *child != key.process)
        .unwrap_or(process);
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process) };
    if handle.is_null() {
        return String::new();
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    program_name(process_file_name(handle.as_raw_handle()).unwrap_or_default())
}

/// A program's file name without `.exe`.
fn program_name(mut file: String) -> String {
    if let Some(stem) = file.len().checked_sub(4)
        && file
            .get(stem..)
            .is_some_and(|extension| extension.eq_ignore_ascii_case(".exe"))
    {
        file.truncate(stem);
    }
    file
}

/// The windows that `list` passes to the callback it is given.
fn enumerate(
    list: impl FnOnce(Option<unsafe extern "system" fn(HWND, LPARAM) -> i32>, LPARAM),
) -> Vec<HWND> {
    unsafe extern "system" fn collect(window: HWND, data: LPARAM) -> i32 {
        // SAFETY: `data` is the vector below, which outlives the
        // enumeration and is not used by anything else meanwhile.
        unsafe { &mut *(data as *mut Vec<HWND>) }.push(window);
        1
    }
    let mut windows: Vec<HWND> = Vec::new();
    list(Some(collect), &raw mut windows as LPARAM);
    windows
}

/// Every top-level window, frontmost first.
fn top_level_windows() -> Vec<HWND> {
    enumerate(|callback, data| unsafe {
        EnumWindows(callback, data);
    })
}

fn thread_and_process(window: HWND) -> Option<(u32, u32)> {
    let mut process = 0;
    let thread = unsafe { GetWindowThreadProcessId(window, &mut process) };
    (thread != 0 && process != 0).then_some((thread, process))
}

fn minimized(window: HWND) -> bool {
    unsafe { IsIconic(window) != 0 }
}

/// Whether the window is visible to the user or minimized. Suspended Store
/// apps and windows on other virtual desktops are cloaked: they are visible
/// to programs only.
fn shown(window: HWND) -> bool {
    let mut cloaked = 0u32;
    unsafe {
        IsWindowVisible(window) != 0
            && (DwmGetWindowAttribute(
                window,
                DWMWA_CLOAKED as u32,
                (&raw mut cloaked).cast(),
                size_of::<u32>() as u32,
            ) < 0
                || cloaked == 0)
    }
}

/// The visible area of a window, without the invisible resize borders.
fn frame_area(window: HWND) -> Option<Rect> {
    let mut area = RECT::default();
    let result = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            (&raw mut area).cast(),
            size_of::<RECT>() as u32,
        )
    };
    (result >= 0 && area.right > area.left && area.bottom > area.top)
        .then(|| Rect::new(area.left, area.top, area.right, area.bottom))
}

fn class_name(window: HWND) -> String {
    let mut name = [0u16; 64];
    let length = unsafe { GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) };
    String::from_utf16_lossy(&name[..(length.max(0) as usize).min(name.len())])
}

/// The window's title, read without waiting for the thread of the window.
/// `GetWindowTextW` waits if the window is this process's own, whose thread
/// may in turn be waiting for the host to stop.
fn window_text(window: HWND) -> String {
    let mut text = [0u16; 256];
    let length = unsafe { InternalGetWindowText(window, text.as_mut_ptr(), text.len() as i32) };
    String::from_utf16_lossy(&text[..(length.max(0) as usize).min(text.len())])
}

/// The window a menu or list without an owner was opened from, or null.
fn unowned_popup_host(popup: HWND) -> HWND {
    let class = class_name(popup);
    let menu = class == MENU_CLASS;
    if !menu && !LIST_CLASSES.contains(&class.as_str()) {
        return std::ptr::null_mut();
    }
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let read = thread_and_process(popup)
        .is_some_and(|(thread, _)| unsafe { GetGUIThreadInfo(thread, &mut info) } != 0);
    match (read, menu) {
        (false, _) => std::ptr::null_mut(),
        (true, true) => info.hwndMenuOwner,
        (true, false) => info.hwndActive,
    }
}

/// The pop-ups to draw over the window, from back to front: the menus,
/// dialogs, and other windows that belong to it. Windows 11 24H2 can add some
/// of them to the window's picture, but leaves out menus and windows with a
/// title bar.
fn popups(key: WindowKey) -> Vec<(HWND, Rect)> {
    let mut popups = top_level_windows()
        .into_iter()
        // Windows keeps the windows another one owns in front of it. Most
        // windows are invisible, and that is the quickest check.
        .take_while(|&window| window != key.hwnd())
        .filter(|&window| {
            (unsafe { IsWindowVisible(window) }) != 0 && key.owns(window) && shown(window)
        })
        .filter_map(|window| Some((window, frame_area(window)?)))
        .take(MAX_POPUPS)
        .collect::<Vec<_>>();
    popups.reverse();
    popups
}

/// Capture of one app window, on its own thread. The picture has the
/// window's size and follows it; where the window is does not matter.
pub struct WindowCapture {
    shared: Arc<CaptureShared>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl WindowCapture {
    /// Start capturing, and wait for the window's first picture.
    pub fn new(key: WindowKey) -> Result<Self, Box<dyn Error>> {
        let shared = Arc::new(CaptureShared::new(0, 0, 1));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = thread::Builder::new()
            .name("topvnc-window-capture".into())
            .spawn({
                let (shared, stop) = (Arc::clone(&shared), Arc::clone(&stop));
                move || {
                    enable_thread_dpi_awareness();
                    if let Err(error) = capture_window(key, &shared, &stop) {
                        shared.fail(error.as_ref());
                    }
                }
            })?;
        // Dropping the capture on failure stops the thread.
        let capture = Self {
            shared,
            stop,
            thread: Some(thread),
        };
        if capture.shared.missing_first_frames(FIRST_FRAME_TIMEOUT)? != 0 {
            return Err("Windows did not deliver a picture of this window".into());
        }
        Ok(capture)
    }

    /// Wait up to one frame interval for changes, then draw them into
    /// `framebuffer` and append the regions that changed to `damage`. Once
    /// the window has another size, the framebuffer is replaced by one of
    /// that size; returns whether it was.
    pub fn next_frame(
        &self,
        framebuffer: &mut Framebuffer,
        damage: &mut Vec<Rect>,
    ) -> Result<bool, Box<dyn Error>> {
        let mut state = self.shared.wait_for_change()?;
        if !state.changed {
            return Ok(false);
        }
        let Rect { right, bottom, .. } = state.image.bounds();
        let resized =
            (framebuffer.width(), framebuffer.height()) != (right as usize, bottom as usize);
        if resized {
            *framebuffer = Framebuffer::new(right as u16, bottom as u16)?;
            state.captured.clear();
            state.captured.push(Rect::new(0, 0, right, bottom));
        }
        state.present(framebuffer.pixels_mut(), damage);
        Ok(resized)
    }
}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Tells the capture thread that a window delivered a frame.
#[derive(Default)]
struct FrameSignal {
    arrived: Mutex<bool>,
    changed: Condvar,
}

impl FrameSignal {
    fn set(&self) {
        *self.arrived.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_one();
    }

    fn wait(&self, timeout: Duration) {
        let arrived = self.arrived.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut arrived, _) = self
            .changed
            .wait_timeout_while(arrived, timeout, |arrived| !*arrived)
            .unwrap_or_else(PoisonError::into_inner);
        *arrived = false;
    }
}

/// The graphics device that receives the windows' pictures.
struct CaptureDevice {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// `device`, as the capture API wants it.
    interop: IDirect3DDevice,
    signal: Arc<FrameSignal>,
    gpu_priority_raised: bool,
}

impl CaptureDevice {
    fn new() -> Result<Self, Box<dyn Error>> {
        Self::on_adapter(None)
    }

    fn on_adapter(adapter: Option<&IDXGIAdapter1>) -> Result<Self, Box<dyn Error>> {
        let mut device = None;
        let mut context = None;
        let adapter = adapter.map(Interface::cast::<IDXGIAdapter>).transpose()?;
        let driver = if adapter.is_some() {
            D3D_DRIVER_TYPE_UNKNOWN
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };
        unsafe {
            D3D11CreateDevice(
                adapter.as_ref(),
                driver,
                HMODULE(std::ptr::null_mut()),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|error| format!("could not create the graphics capture device: {error}"))?;
        }
        let device: ID3D11Device = device.ok_or("Direct3D did not return a capture device")?;
        let context: ID3D11DeviceContext =
            context.ok_or("Direct3D did not return a device context")?;
        // Windows uses the device on its own threads to deliver frames.
        let _ = unsafe {
            context
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true)
        };
        let dxgi: IDXGIDevice = device.cast()?;
        // Copies should not queue behind a game's rendering.
        let gpu_priority_raised = unsafe { dxgi.SetGPUThreadPriority(7) }.is_ok();
        let interop = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
        Ok(Self {
            device,
            context,
            interop,
            signal: Arc::default(),
            gpu_priority_raised,
        })
    }
}

/// A complete display acquired through the same API as app windows.
pub(super) struct MonitorCapture {
    layer: Layer,
    device: CaptureDevice,
    origin: (usize, usize),
    changed: Vec<Rect>,
    first_frame_pending: bool,
}

impl MonitorCapture {
    pub(super) fn new(
        output: &AttachedOutput,
        origin: (usize, usize),
    ) -> Result<Self, Box<dyn Error>> {
        let desc = unsafe { output.output.GetDesc()? };
        let factory = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { factory.CreateForMonitor(desc.Monitor)? };
        let size = item.Size()?;
        let area = output.area.rect;
        if (size.Width, size.Height) != (area.right - area.left, area.bottom - area.top) {
            return Err("monitor size changed while starting Windows Graphics Capture".into());
        }
        let device = CaptureDevice::on_adapter(Some(&output.adapter))?;
        Ok(Self {
            layer: Layer::from_item(&item, &device, false)?,
            device,
            origin,
            changed: Vec::new(),
            first_frame_pending: true,
        })
    }

    pub(super) fn gpu_priority_raised(&self) -> bool {
        self.device.gpu_priority_raised
    }

    pub(super) fn next_frame(&mut self, shared: &CaptureShared) -> Result<(), Box<dyn Error>> {
        self.device.signal.wait(FRAME_TIMEOUT);
        if secure_desktop_shown() {
            return Err(graphics_secure_desktop());
        }
        self.changed.clear();
        if self
            .layer
            .take_frames(&self.device, &mut self.changed)?
            .is_some()
        {
            return Err("monitor size changed during Windows Graphics Capture".into());
        }
        if self.changed.is_empty() {
            return Ok(());
        }
        let mapped = self.layer.map(&self.device)?;
        let surface = mapped.surface()?;
        let mut state = shared.lock()?;
        let state = &mut *state;
        for rect in self.changed.drain(..) {
            if let Some(changed) = state.image.copy_from_at(&surface, rect, self.origin) {
                state.captured.push(changed);
            }
        }
        if state.captured.len() > MAX_PENDING_RECTS {
            state.captured.clear();
            state.captured.push(state.image.bounds());
        }
        if self.first_frame_pending {
            self.first_frame_pending = false;
            state.first_frames_pending -= 1;
        }
        state.changed = true;
        shared.changed.notify_all();
        Ok(())
    }
}

/// The latest picture of one window: the chosen one or a pop-up over it. A
/// window that gets another size needs a new layer. The frame pool could be
/// recreated instead, but it may then deliver nothing until the app draws.
struct Layer {
    pool: Direct3D11CaptureFramePool,
    /// Identifies the pool's event handler.
    frame_arrived: i64,
    session: GraphicsCaptureSession,
    /// The size of the pool's frames and of `picture`.
    size: SizeInt32,
    /// The picture, readable by the CPU, once one arrived at this size.
    picture: Option<ID3D11Texture2D>,
    /// Windows reports which parts of a frame changed.
    reports_changes: bool,
    /// Changes were missed, or there is no picture: the next frame must be
    /// copied in full.
    full_frame_pending: bool,
}

impl Layer {
    fn new(window: HWND, device: &CaptureDevice) -> Result<Self, Box<dyn Error>> {
        let items = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem =
            unsafe { items.CreateForWindow(windows::Win32::Foundation::HWND(window))? };
        Self::from_item(&item, device, true)
    }

    fn from_item(
        item: &GraphicsCaptureItem,
        device: &CaptureDevice,
        hide_border: bool,
    ) -> Result<Self, Box<dyn Error>> {
        let size = item.Size()?;
        validate_size(size)?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device.interop,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )?;
        let signal = Arc::clone(&device.signal);
        let frame_arrived = pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
            signal.set();
            Ok(())
        }))?;
        let session = pool.CreateCaptureSession(item)?;
        // Each of these needs a newer Windows than capture itself does.
        let reports_changes = session
            .SetDirtyRegionMode(GraphicsCaptureDirtyRegionMode::ReportOnly)
            .is_ok();
        // One millisecond; some versions otherwise deliver 60 frames a
        // second at most.
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000 });
        if hide_border {
            let _ = session.SetIsBorderRequired(false);
        }
        let layer = Self {
            pool,
            frame_arrived,
            session,
            size,
            picture: None,
            reports_changes,
            full_frame_pending: true,
        };
        layer.session.StartCapture()?;
        Ok(layer)
    }

    fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.size.Width, self.size.Height)
    }

    /// Copy the newest of the frames that arrived, and append the regions
    /// that changed to `changed`. Frames of another size are not used;
    /// returns that size if the newest frame has one.
    fn take_frames(
        &mut self,
        device: &CaptureDevice,
        changed: &mut Vec<Rect>,
    ) -> Result<Option<SizeInt32>, Box<dyn Error>> {
        let start = changed.len();
        let bounds = self.bounds();
        let mut newest: Option<CapturedFrame> = None;
        let mut resized = None;
        while let Some(frame) = CapturedFrame::next(&self.pool)? {
            let size = frame.0.ContentSize()?;
            if size != self.size {
                resized = Some(size);
                self.full_frame_pending = true;
                continue;
            }
            resized = None;
            if self.full_frame_pending || !self.reports_changes {
                self.full_frame_pending = false;
                changed.push(bounds);
            } else {
                for region in frame.0.DirtyRegions()? {
                    let region = Rect::new(
                        region.X,
                        region.Y,
                        region.X.saturating_add(region.Width),
                        region.Y.saturating_add(region.Height),
                    );
                    changed.extend(region.intersect(bounds));
                }
            }
            newest = Some(frame);
        }
        let Some(frame) = newest else {
            return Ok(resized);
        };
        if changed.len() - start > MAX_REGION_COPIES || changed[start..].contains(&bounds) {
            changed.truncate(start);
            changed.push(bounds);
        }
        let access: IDirect3DDxgiInterfaceAccess = frame.0.Surface()?.cast()?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
        let picture = match &mut self.picture {
            Some(picture) => picture,
            missing => missing.insert(staging_texture(
                &device.device,
                self.size.Width as u32,
                self.size.Height as u32,
            )?),
        };
        for rect in &changed[start..] {
            let region = D3D11_BOX {
                left: rect.left as u32,
                top: rect.top as u32,
                front: 0,
                right: rect.right as u32,
                bottom: rect.bottom as u32,
                back: 1,
            };
            unsafe {
                device.context.CopySubresourceRegion(
                    &*picture,
                    0,
                    region.left,
                    region.top,
                    0,
                    &texture,
                    0,
                    Some(&region),
                );
            }
        }
        Ok(resized)
    }

    /// Make the picture readable until the result is dropped.
    fn map<'a>(&'a self, device: &'a CaptureDevice) -> Result<MappedLayer<'a>, Box<dyn Error>> {
        let picture = self
            .picture
            .as_ref()
            .ok_or("the window has no picture yet")?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            device
                .context
                .Map(picture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        }
        Ok(MappedLayer {
            mapped,
            size: validate_size(self.size)?,
            _texture: MappedTexture {
                context: &device.context,
                texture: picture,
            },
        })
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.frame_arrived);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// A window's picture while the CPU can read it.
struct MappedLayer<'a> {
    mapped: D3D11_MAPPED_SUBRESOURCE,
    size: (u16, u16),
    _texture: MappedTexture<'a>,
}

impl MappedLayer<'_> {
    fn surface(&self) -> Result<CaptureSurface<'_>, Box<dyn Error>> {
        mapped_surface(&self.mapped, self.size.0, self.size.1, Rotation::Identity)
    }
}

/// A frame that goes back to its pool when dropped.
struct CapturedFrame(Direct3D11CaptureFrame);

impl CapturedFrame {
    fn next(pool: &Direct3D11CaptureFramePool) -> windows::core::Result<Option<Self>> {
        match pool.TryGetNextFrame() {
            Ok(frame) => Ok(Some(Self(frame))),
            // "No frame" is reported as an error without an error code.
            Err(error) if error.code().is_ok() => Ok(None),
            Err(error) => Err(error),
        }
    }
}

impl Drop for CapturedFrame {
    fn drop(&mut self) {
        let _ = self.0.Close();
    }
}

fn validate_size(size: SizeInt32) -> Result<(u16, u16), Box<dyn Error>> {
    let width = u16::try_from(size.Width).map_err(|_| "window width is outside VNC limits")?;
    let height = u16::try_from(size.Height).map_err(|_| "window height is outside VNC limits")?;
    validate_capture_dimensions(width, height)?;
    Ok((width, height))
}

/// A pop-up drawn over the window.
struct Popup {
    window: HWND,
    layer: Layer,
    /// Its top-left corner in the window's picture.
    origin: (i32, i32),
}

impl Popup {
    /// The part of the window's picture it covers.
    fn area(&self) -> Rect {
        self.layer.bounds().offset(self.origin.0, self.origin.1)
    }
}

/// The chosen window and the pop-ups over it.
struct WindowScene {
    key: WindowKey,
    device: CaptureDevice,
    window: Layer,
    /// From back to front.
    popups: Vec<Popup>,
    /// Pop-ups that Windows does not capture, until they close.
    refused: Vec<HWND>,
    /// Regions of the window's picture to draw again.
    redraw: Vec<Rect>,
    pacer: ResizePacer,
}

impl WindowScene {
    fn new(key: WindowKey) -> Result<Self, Box<dyn Error>> {
        let device = CaptureDevice::new()?;
        let window = Layer::new(key.hwnd(), &device)
            .map_err(|error| format!("Windows does not capture this window: {error}"))?;
        Ok(Self {
            key,
            device,
            window,
            popups: Vec::new(),
            refused: Vec::new(),
            redraw: Vec::new(),
            pacer: ResizePacer::default(),
        })
    }

    /// Follow menus and other pop-ups as they open, move, and close.
    fn update_popups(&mut self) {
        let Some(area) = self.key.live_area() else {
            return;
        };
        let open = popups(self.key);
        self.refused
            .retain(|refused| open.iter().any(|(window, _)| window == refused));
        let mut previous = std::mem::take(&mut self.popups);
        for (window, place) in open {
            let origin = (place.left - area.left, place.top - area.top);
            if let Some(index) = previous.iter().position(|popup| popup.window == window) {
                let mut popup = previous.remove(index);
                // It moved, or others before it closed or changed places.
                if index != 0 || popup.origin != origin {
                    self.redraw.push(popup.area());
                    popup.origin = origin;
                    self.redraw.push(popup.area());
                }
                self.popups.push(popup);
            } else if !self.refused.contains(&window) {
                match Layer::new(window, &self.device) {
                    Ok(layer) => self.popups.push(Popup {
                        window,
                        layer,
                        origin,
                    }),
                    Err(_) => self.refused.push(window),
                }
            }
        }
        self.redraw.extend(previous.iter().map(Popup::area));
    }

    /// Take the frames that arrived.
    fn update_pictures(&mut self, now: Instant) -> Result<(), Box<dyn Error>> {
        if let Some(size) = self.window.take_frames(&self.device, &mut self.redraw)? {
            self.pacer.changed((size.Width, size.Height), now);
        } else if !self.window.full_frame_pending {
            self.pacer.unchanged();
        }
        if self.pacer.take_due(now)
            // A minimized window has the size of its caption.
            && self.key.state() == WindowState::Live
        {
            self.window = Layer::new(self.key.hwnd(), &self.device)?;
        }
        let mut changed = Vec::new();
        for popup in &mut self.popups {
            // A pop-up that cannot be captured any more keeps its last
            // picture until it closes; it must not stop the window.
            let resized = popup
                .layer
                .take_frames(&self.device, &mut changed)
                .unwrap_or_default();
            let (x, y) = popup.origin;
            self.redraw
                .extend(changed.drain(..).map(|rect| rect.offset(x, y)));
            if resized.is_some()
                && let Ok(layer) = Layer::new(popup.window, &self.device)
            {
                self.redraw.push(popup.area());
                popup.layer = layer;
            }
        }
        Ok(())
    }

    /// Draw what changed into the image shared with the serving loop.
    fn draw(&mut self, shared: &CaptureShared) -> Result<(), Box<dyn Error>> {
        if self.redraw.is_empty() || self.window.picture.is_none() {
            return Ok(());
        }
        let bounds = self.window.bounds();
        // Mapping waits for the copies, so it happens before locking.
        let window = self.window.map(&self.device)?;
        let popups = self
            .popups
            .iter()
            // Without a picture yet, or with one that fails to map.
            .filter_map(|popup| Some((popup.layer.map(&self.device).ok()?, popup.origin)))
            .collect::<Vec<_>>();
        let surface = window.surface()?;
        {
            let mut state = shared.lock()?;
            let state = &mut *state;
            if state.image.bounds() != bounds {
                // Viewers get the new size and its pixels together.
                state.image = DesktopImage::new(window.size.0, window.size.1);
                state.captured.clear();
                self.redraw.clear();
            }
            if self.redraw.is_empty() || self.redraw.len() > MAX_PENDING_RECTS {
                self.redraw.clear();
                self.redraw.push(bounds);
            }
            // Regions can overlap: each is drawn from back to front before
            // the next, so nothing is blended twice.
            for rect in self.redraw.drain(..) {
                let Some(drawn) = state.image.copy_from_at(&surface, rect, (0, 0)) else {
                    continue;
                };
                for (popup, origin) in &popups {
                    state.image.blend_from(&popup.surface()?, *origin, drawn);
                }
                state.captured.push(drawn);
            }
            if state.captured.len() > MAX_PENDING_RECTS {
                state.captured.clear();
                state.captured.push(bounds);
            }
            state.first_frames_pending = 0;
            state.changed = true;
        }
        shared.changed.notify_all();
        Ok(())
    }
}

/// A window's picture: 0x00RRGGBB pixels and their width and height.
pub type WindowImage = (Vec<u32>, (u16, u16));

/// Takes single pictures of windows, for viewers choosing one. See
/// `specs/027-window-preview-cards/spec.md`. Each picture is a capture of
/// its own; the graphics device is kept between them.
#[derive(Default)]
pub struct WindowCamera {
    device: Option<CaptureDevice>,
}

impl WindowCamera {
    /// A picture of the window, 0x00RRGGBB pixels at the window's own size,
    /// without the menus and dialogs over it. `None` while the window is
    /// minimized, hidden, or closed, when Windows has nothing to capture.
    pub fn picture(&mut self, key: WindowKey) -> Result<Option<WindowImage>, Box<dyn Error>> {
        if key.state() != WindowState::Live {
            return Ok(None);
        }
        keep_runtime_loaded();
        let result = self.capture(key);
        if result.is_err() {
            // A lost device fails every capture: start with a new one.
            self.device = None;
        }
        result.map(Some)
    }

    fn capture(&mut self, key: WindowKey) -> Result<WindowImage, Box<dyn Error>> {
        let device = match &mut self.device {
            Some(device) => device,
            missing => missing.insert(CaptureDevice::new()?),
        };
        let mut layer = Layer::new(key.hwnd(), device)?;
        let deadline = Instant::now() + PICTURE_TIMEOUT;
        let mut changed = Vec::new();
        while layer.picture.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("Windows did not deliver a picture of this window".into());
            }
            device.signal.wait(left);
            if layer.take_frames(device, &mut changed)?.is_some() {
                // The window has another size than when capture started.
                layer = Layer::new(key.hwnd(), device)?;
            }
        }
        let mapped = layer.map(device)?;
        let (width, height) = mapped.size;
        let mut pixels = vec![0; usize::from(width) * usize::from(height)];
        mapped.surface()?.copy_rect(
            Rect::new(0, 0, i32::from(width), i32::from(height)),
            &mut pixels,
            usize::from(width),
        );
        Ok((pixels, (width, height)))
    }
}

/// Capture the window until stopped or until its capture fails.
fn capture_window(
    key: WindowKey,
    shared: &CaptureShared,
    stop: &AtomicBool,
) -> Result<(), Box<dyn Error>> {
    keep_runtime_loaded();
    let mut scene = WindowScene::new(key)?;
    let mut popups_checked = Instant::now();
    while !stop.load(Ordering::Acquire) {
        let until_check = POPUP_INTERVAL.saturating_sub(popups_checked.elapsed());
        scene.device.signal.wait(until_check);
        if popups_checked.elapsed() >= POPUP_INTERVAL {
            popups_checked = Instant::now();
            scene.update_popups();
        }
        scene.update_pictures(Instant::now())?;
        scene.draw(shared)?;
    }
    Ok(())
}

#[cfg(test)]
mod measurements;
#[cfg(test)]
mod tests;
