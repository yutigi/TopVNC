//! Windows desktop host for `topvnc --serve` and the Server tab: DXGI Desktop
//! Duplication capture, `SendInput` injection, and clipboard sync.

mod app_window;

use crate::app_windows::{DragAnchor, PressFilter, WindowDirectory, preview_jpeg};
use crate::desktop_host::{
    CAPTURE_RETRY_MAX, CAPTURE_RETRY_MIN, CaptureOutage, CaptureSurface, CursorKind, CursorShape,
    DesktopImage, DisplayArea, DisplayChange, DisplayFollower, DisplayPlan, DisplaySelection,
    Downscaler, KeyIdentity, MAX_DISPLAYS, MouseMode, PointerModeHint, PointerOwner,
    PointerTransition, Rect, RemoteInputState, Rotation, WHEEL_DELTA, absolute_mouse_coordinate,
    connected_displays, is_secure_attention, native_coordinate, served_size, unicode_key_units,
    validate_capture_dimensions, windows_key_identity,
};
use crate::desktop_host::{
    MAX_CLIPBOARD_CHARS, ServeOptions, ServerNotice, VirtualKey, parse_serve_arguments,
    report_serving,
};
use crate::elevation::{self, NO_ELEVATE_FLAG};
use crate::service_pipe::{UI_PIPE_FLAG, WindowPipe};
use app_window::{WindowCamera, WindowCapture, WindowKey};
use std::collections::HashSet;
use std::error::Error;
use std::io::Write;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use topvnc::{
    BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, BUTTON_WHEEL_DOWN,
    BUTTON_WHEEL_LEFT, BUTTON_WHEEL_RIGHT, BUTTON_WHEEL_UP, CaptureStatus, ClientEvent, DamageRect,
    Framebuffer, InputStatus, ServedWindow, ServerConfig, SourceRequest, VncServer, WindowState,
};
use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION,
    DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180,
    DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_MORE_DATA, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, DXGI_OUTPUT_DESC, IDXGIAdapter1, IDXGIDevice,
    IDXGIFactory1, IDXGIOutput, IDXGIOutput1, IDXGIOutput6, IDXGIOutputDuplication,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::core::{BOOL, Interface};
use windows_sys::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
    QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, GENERIC_ALL, GetLastError,
    GlobalFree, HANDLE, POINT, SetLastError,
};
use windows_sys::Win32::Media::{TIMERR_NOERROR, timeBeginPeriod, timeEndPeriod};
use windows_sys::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
    TOKEN_QUERY, TokenIntegrityLevel,
};
use windows_sys::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    SetConsoleCtrlHandler,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard,
    SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetThreadDesktop, GetUserObjectInformationW, HDESK,
    OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, GetPriorityClass, HIGH_PRIORITY_CLASS, INFINITE,
    OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    ProcessPowerThrottling, QueryFullProcessImageNameW, SetPriorityClass, SetProcessInformation,
    WaitForSingleObject,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    SetProcessDpiAwarenessContext, SetThreadDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, MapVirtualKeyW, SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSOR_SUPPRESSED, CURSORINFO, CreateWindowExW, DestroyWindow, GetCursorInfo,
    GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId,
    MONITORINFOF_PRIMARY, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SetProcessDPIAware, XBUTTON1, XBUTTON2,
};

static SERVER_SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Set in the host agent, which the host service runs as SYSTEM: capture
/// and input then follow the desktop that receives input, including the
/// lock screen and UAC prompts on the secure desktop.
static FOLLOW_INPUT_DESKTOP: AtomicBool = AtomicBool::new(false);
/// Asks the host service to start Ctrl+Alt+Delete; set with
/// [`FOLLOW_INPUT_DESKTOP`].
static SECURE_ATTENTION: OnceLock<fn()> = OnceLock::new();
/// How often the input thread checks which desktop receives input.
const INPUT_DESKTOP_CHECK_INTERVAL: Duration = Duration::from_millis(250);
/// How long one capture poll waits for a new desktop frame.
const FRAME_TIMEOUT_MS: u32 = 50;
const FRAME_TIMEOUT: Duration = Duration::from_millis(FRAME_TIMEOUT_MS as u64);
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(1);
const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How often the monitor layout is compared, to follow displays that are
/// plugged in, unplugged, or made primary without interrupting capture.
const LAYOUT_CHECK_INTERVAL: Duration = Duration::from_millis(500);
/// The shortest time between two lists of the open app windows, however
/// often viewers ask.
const WINDOW_LIST_INTERVAL: Duration = Duration::from_millis(250);
/// Above this many changed rectangles, copy the whole frame to the CPU once.
const MAX_REGION_COPIES: usize = 64;
/// Captured regions waiting for the serving loop; beyond this they collapse
/// to the whole image.
const MAX_PENDING_RECTS: usize = 256;
/// Monitors GDI may report; more than any desktop attaches.
const MAX_MONITORS: usize = 64;
const MAX_POINTER_SHAPE_BYTES: u32 = 16 * 1024 * 1024;
const MAX_FRAME_METADATA_BYTES: u32 = 16 * 1024 * 1024;

unsafe extern "system" fn console_control_handler(control: u32) -> i32 {
    if matches!(
        control,
        CTRL_C_EVENT
            | CTRL_BREAK_EVENT
            | CTRL_CLOSE_EVENT
            | CTRL_LOGOFF_EVENT
            | CTRL_SHUTDOWN_EVENT
    ) {
        SERVER_SHUTDOWN_REQUESTED.store(true, Ordering::Release);
        1
    } else {
        0
    }
}

/// Where the served display sits on the Windows virtual desktop, in physical
/// pixels. Shared with the input thread to place the pointer.
#[derive(Debug, Clone, Copy)]
struct DisplayPlacement {
    left: i32,
    top: i32,
    width: u16,
    height: u16,
    /// The framebuffer size viewers see, smaller than the display when the
    /// served image is scaled down.
    served_width: u16,
    served_height: u16,
}

impl DisplayPlacement {
    /// The desktop point under the center of a served pixel. This also
    /// clamps a framebuffer briefly larger than a display that just shrank.
    fn point(&self, x: u16, y: u16) -> (i32, i32) {
        (
            self.left + i32::from(native_coordinate(x, self.served_width, self.width)),
            self.top + i32::from(native_coordinate(y, self.served_height, self.height)),
        )
    }
}

/// Where remote input goes. Shared with the input thread.
#[derive(Debug, Clone, Copy)]
enum InputTarget {
    Display(DisplayPlacement),
    /// One app window, which viewers see at `served` pixels. Input must not
    /// reach other windows: viewers cannot see those.
    Window {
        key: WindowKey,
        served: (u16, u16),
    },
}

/// A JPEG picture of a window and its size, or `None` without one.
type WindowPicture = Option<((u16, u16), Vec<u8>)>;

/// Pictures of windows for viewers choosing one, made on a thread of their
/// own so that the served picture never waits for them. See
/// `specs/027-window-preview-cards/spec.md`.
#[derive(Default)]
struct WindowPictures {
    /// Started with the first request; it ends when this is dropped.
    worker: Option<PictureWorker>,
    /// Windows whose pictures are being made. A request for one of them is
    /// answered by that picture.
    pending: HashSet<u32>,
}

/// The thread that makes the pictures: the windows to picture, and the
/// pictures it made.
struct PictureWorker {
    jobs: mpsc::Sender<(u32, WindowKey)>,
    finished: mpsc::Receiver<(u32, WindowPicture)>,
}

impl WindowPictures {
    /// Start making a picture of window `id`.
    fn request(&mut self, id: u32, key: WindowKey) -> Result<(), Box<dyn Error>> {
        if self.pending.contains(&id) {
            return Ok(());
        }
        let worker = match &mut self.worker {
            Some(worker) => worker,
            missing => {
                let (jobs, received) = mpsc::channel::<(u32, WindowKey)>();
                let (done, finished) = mpsc::channel();
                thread::Builder::new()
                    .name("topvnc-window-pictures".into())
                    .spawn(move || {
                        enable_thread_dpi_awareness();
                        let mut camera = WindowCamera::default();
                        for (id, key) in received {
                            // Viewers show the app's name without a picture.
                            let picture = camera
                                .picture(key)
                                .ok()
                                .flatten()
                                .and_then(|(pixels, size)| preview_jpeg(&pixels, size).ok());
                            if done.send((id, picture)).is_err() {
                                break;
                            }
                        }
                    })?;
                missing.insert(PictureWorker { jobs, finished })
            }
        };
        worker
            .jobs
            .send((id, key))
            .map_err(|_| "the window picture thread stopped")?;
        self.pending.insert(id);
        Ok(())
    }

    /// The pictures made since the last call.
    fn finished(&mut self) -> Vec<(u32, WindowPicture)> {
        let Some(worker) = &self.worker else {
            return Vec::new();
        };
        let finished: Vec<_> = worker.finished.try_iter().collect();
        for (id, _) in &finished {
            self.pending.remove(id);
        }
        finished
    }
}

/// The app window viewers chose instead of a display.
struct ServedApp {
    /// Its number in the list viewers get.
    id: u32,
    key: WindowKey,
    /// `None` after capture failed, until it is tried again, and once the
    /// window closed.
    capture: Option<WindowCapture>,
    closed: bool,
    next_retry: Instant,
    retry_delay: Duration,
    desktop_checked: Instant,
    /// The lock screen or an administrator prompt is shown.
    secure_desktop: bool,
}

impl ServedApp {
    /// Show the window on the host and start capturing it.
    fn open(id: u32, key: WindowKey) -> Result<Self, Box<dyn Error>> {
        key.show();
        Ok(Self {
            id,
            key,
            capture: Some(WindowCapture::new(key)?),
            closed: false,
            next_retry: Instant::now(),
            retry_delay: CAPTURE_RETRY_MIN,
            desktop_checked: Instant::now(),
            secure_desktop: false,
        })
    }

    /// What viewers are told about the window. One that closed stays closed,
    /// even if Windows gives its handle to another one.
    fn served(&mut self) -> ServedWindow {
        let state = match self.key.state() {
            _ if self.closed => WindowState::Closed,
            WindowState::Closed => {
                self.closed = true;
                self.capture = None;
                WindowState::Closed
            }
            WindowState::Live if self.capture.is_none() => WindowState::Unavailable,
            state => state,
        };
        ServedWindow { id: self.id, state }
    }

    /// What viewers that do not know about app windows are told, or why a
    /// window that is open does not change.
    fn capture_status(&mut self, state: WindowState) -> CaptureStatus {
        if self.desktop_checked.elapsed() >= LAYOUT_CHECK_INTERVAL {
            self.desktop_checked = Instant::now();
            self.secure_desktop = secure_desktop_shown();
        }
        match state {
            _ if self.secure_desktop => CaptureStatus::SecureDesktop,
            WindowState::Live => CaptureStatus::Live,
            _ => CaptureStatus::Unavailable,
        }
    }

    /// Start a capture that failed again, once it is time.
    fn retry(&mut self) {
        if self.capture.is_some()
            || Instant::now() < self.next_retry
            || self.key.state() != WindowState::Live
        {
            return;
        }
        match WindowCapture::new(self.key) {
            Ok(capture) => {
                self.capture = Some(capture);
                self.retry_delay = CAPTURE_RETRY_MIN;
            }
            Err(_) => {
                self.next_retry = Instant::now() + self.retry_delay;
                self.retry_delay = (self.retry_delay * 2).min(CAPTURE_RETRY_MAX);
            }
        }
    }

    /// Wait up to one frame interval for changes; see
    /// [`WindowCapture::next_frame`]. A failure stops this capture.
    fn next_frame(
        &mut self,
        framebuffer: &mut Framebuffer,
        damage: &mut Vec<Rect>,
    ) -> Result<bool, Box<dyn Error>> {
        self.retry();
        let Some(capture) = &self.capture else {
            thread::sleep(FRAME_TIMEOUT);
            return Ok(false);
        };
        let result = capture.next_frame(framebuffer, damage);
        if result.is_err() {
            self.capture = None;
            self.next_retry = Instant::now() + self.retry_delay;
        }
        result
    }
}

/// What viewers see: the captured image itself, or a downscaled copy.
struct ServedImage {
    scaled: Option<(Downscaler, Framebuffer)>,
    regions: Vec<DamageRect>,
}

impl ServedImage {
    fn new(native: (u16, u16), scale: f32) -> Result<Self, Box<dyn Error>> {
        let served = served_size(native.0, native.1, scale);
        let scaled = if served == native {
            None
        } else {
            Some((
                Downscaler::new(native, served),
                Framebuffer::new(served.0, served.1)?,
            ))
        };
        Ok(Self {
            scaled,
            regions: Vec::new(),
        })
    }

    fn size(&self, captured: &Framebuffer) -> (u16, u16) {
        let image = self.image(captured);
        (image.width() as u16, image.height() as u16)
    }

    fn image<'a>(&'a self, captured: &'a Framebuffer) -> &'a Framebuffer {
        self.scaled
            .as_ref()
            .map_or(captured, |(_, framebuffer)| framebuffer)
    }

    /// Bring the served image up to date with `damage`, in captured pixels.
    /// `regions` then holds the served regions that changed.
    fn update(&mut self, captured: &Framebuffer, damage: &[Rect]) {
        self.regions.clear();
        match &mut self.scaled {
            None => self.regions.extend(damage.iter().map(damage_rect)),
            Some((scaler, served)) => {
                for rect in damage {
                    if let Some(area) = scaler.served_rect(*rect) {
                        scaler.scale(captured.pixels(), served.pixels_mut(), area);
                        self.regions.push(damage_rect(&area));
                    }
                }
            }
        }
    }
}

const GRAPHICS_CAPTURE_FLAG: &str = "--graphics-capture";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureBackend {
    Automatic,
    Duplication,
    Graphics,
}

fn parse_windows_serve_options(
    arguments: &[String],
) -> Result<(ServeOptions, CaptureBackend), &'static str> {
    let mut backend = CaptureBackend::Automatic;
    let mut options = Vec::new();
    for argument in arguments {
        if argument == GRAPHICS_CAPTURE_FLAG {
            if backend == CaptureBackend::Graphics {
                return Err("--graphics-capture may be specified only once");
            }
            backend = CaptureBackend::Graphics;
        } else {
            options.push(argument.clone());
        }
    }
    parse_serve_arguments(&options).map(|options| (options, backend))
}

/// Run `topvnc --serve` until the console asks the server to stop. Without
/// administrator rights, the server runs in TopVNC started as administrator
/// after approval, and this console shows its messages.
pub fn run(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    if let [flag, name, options @ ..] = arguments
        && flag == UI_PIPE_FLAG
    {
        return serve_for_console(name, options);
    }
    let no_elevate = arguments.iter().any(|argument| argument == NO_ELEVATE_FLAG);
    let arguments = arguments
        .iter()
        .filter(|argument| *argument != NO_ELEVATE_FLAG)
        .cloned()
        .collect::<Vec<_>>();
    let (options, backend) = parse_windows_serve_options(&arguments)?;
    options.tls.server()?;
    // Capture sizes, cursor positions, and injected pointer coordinates must
    // all be physical pixels, even on scaled displays.
    enable_dpi_awareness();
    let password = if options.allow_insecure {
        eprintln!("WARNING: RFB clients will be unauthenticated. Bind only to a trusted network.");
        None
    } else {
        let password = rpassword::prompt_password("VNC server password: ")?;
        if password.is_empty() {
            return Err("server password must not be empty".into());
        }
        Some(password)
    };
    if !no_elevate && !elevation::is_elevated() {
        eprintln!(
            "Asking Windows for administrator approval, so remote input also reaches apps that \
             run as administrator, such as Task Manager."
        );
        match elevation::serve_elevated(&arguments, password.as_deref()) {
            Ok(0) => return Ok(()),
            Ok(code) => {
                return Err(format!(
                    "the server started as administrator stopped (exit code {code})"
                )
                .into());
            }
            Err(error) => eprintln!("{error} Serving without administrator rights."),
        }
    }
    SERVER_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
    if unsafe { SetConsoleCtrlHandler(Some(console_control_handler), 1) } == 0 {
        return Err("could not register the server shutdown handler".into());
    }
    serve_with_backend(
        options,
        password,
        &SERVER_SHUTDOWN_REQUESTED,
        backend,
        &|notice| match notice {
            // The CLI has no status view; connection counts would only be noise.
            ServerNotice::Connections(_) => {}
            notice => eprintln!("{notice}"),
        },
    )
}

/// `--serve --ui-pipe NAME OPTIONS`: the server a console without
/// administrator rights started as administrator. It reads the password
/// from the pipe, writes its messages there, and stops when that console's
/// TopVNC ends, such as on Ctrl+C there.
fn serve_for_console(name: &str, arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let pipe = Mutex::new(WindowPipe::connect(name)?);
    let result = serve_for_console_with(&pipe, arguments);
    if let Err(error) = &result
        && let Ok(mut pipe) = pipe.lock()
    {
        let _ = writeln!(pipe, "{error}");
    }
    result
}

fn serve_for_console_with(
    pipe: &Mutex<WindowPipe>,
    arguments: &[String],
) -> Result<(), Box<dyn Error>> {
    let (options, backend) = parse_windows_serve_options(arguments)?;
    enable_dpi_awareness();
    let (password, owner) = {
        let mut pipe = pipe.lock().map_err(|_| "the console pipe is unusable")?;
        let password = if options.allow_insecure {
            None
        } else {
            Some(pipe.read_password()?)
        };
        (password, pipe.owner_process_id())
    };
    let owner = owner
        .map(|id| unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, id) })
        .filter(|process| !process.is_null())
        .map(|process| unsafe { OwnedHandle::from_raw_handle(process) })
        .ok_or("could not find the console that started this server")?;
    SERVER_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
    thread::Builder::new()
        .name("topvnc-console-watch".into())
        .spawn(move || {
            unsafe { WaitForSingleObject(owner.as_raw_handle(), INFINITE) };
            SERVER_SHUTDOWN_REQUESTED.store(true, Ordering::Release);
        })?;
    serve_with_backend(
        options,
        password,
        &SERVER_SHUTDOWN_REQUESTED,
        backend,
        &|notice| match notice {
            ServerNotice::Connections(_) => {}
            notice => {
                if let Ok(mut pipe) = pipe.lock() {
                    let _ = writeln!(pipe, "{notice}");
                }
            }
        },
    )
}

/// Capture and serve a display until `shutdown` is set. Runs on the calling
/// thread; `report` receives progress from the capture and input threads.
pub fn serve(
    options: ServeOptions,
    password: Option<String>,
    shutdown: &AtomicBool,
    report: &(dyn Fn(ServerNotice) + Sync),
) -> Result<(), Box<dyn Error>> {
    let backend = if FOLLOW_INPUT_DESKTOP.load(Ordering::Acquire) {
        CaptureBackend::Duplication
    } else {
        CaptureBackend::Automatic
    };
    serve_with_backend(options, password, shutdown, backend, report)
}

fn serve_with_backend(
    options: ServeOptions,
    password: Option<String>,
    shutdown: &AtomicBool,
    backend: CaptureBackend,
    report: &(dyn Fn(ServerNotice) + Sync),
) -> Result<(), Box<dyn Error>> {
    let tls = options.tls.server()?;
    report(ServerNotice::Message(if tls.is_some() {
        "TLS 1.3 encrypted transport enabled.".into()
    } else {
        "WARNING: explicit unencrypted TCP transport.".into()
    }));
    if !elevation::is_elevated() {
        report(ServerNotice::Message(elevation::NOT_ELEVATED.into()));
    }
    let ServeOptions {
        tls: _,
        address,
        display,
        allow_insecure,
        scale,
        mouse,
        priority,
        performance,
    } = options;
    // The GUI process stays DPI-unaware for its own windows, so the capture
    // and input threads opt in to physical pixels individually.
    enable_thread_dpi_awareness();
    // The game runs in the foreground; keep capture and encoding on pace.
    let _scheduling = HostScheduling::raise(report);
    if let Err(error) = follow_input_desktop() {
        report(ServerNotice::Message(error));
    }
    let mut follower = DisplayFollower::new(display);
    let (capture, plan) = start_capture(&mut follower, None, backend).map_err(|error| {
        format!(
            "{error}. Run the server in an interactive, unlocked desktop session; \
             services, disconnected Remote Desktop sessions, and the secure desktop cannot be captured"
        )
    })?;
    if capture.uses_graphics_capture {
        report(ServerNotice::Message(
            "At least one shared display uses Windows Graphics Capture.".into(),
        ));
    }
    if !capture.shared.lock()?.gpu_priority_raised {
        report(ServerNotice::Message(
            "Windows did not raise the capture GPU priority; capture may wait behind a busy game."
                .into(),
        ));
    }
    let mut framebuffer = Framebuffer::new(capture.placement.width, capture.placement.height)?;
    let mut damage = Vec::new();
    capture.next_frame(framebuffer.pixels_mut(), &mut damage)?;
    let native = (capture.placement.width, capture.placement.height);
    let mut served = ServedImage::new(native, scale)?;
    served.update(
        &framebuffer,
        &[Rect::new(0, 0, i32::from(native.0), i32::from(native.1))],
    );
    let (served_width, served_height) = served.size(&framebuffer);
    let config = ServerConfig {
        tls,
        priority,
        performance,
        name: "TopVNC Windows Desktop".into(),
        password,
        allow_insecure,
        // The high priority class already covers every thread.
        thread_setup: None,
    };
    let server = VncServer::bind(&address, served.image(&framebuffer).clone(), config)?;
    server.set_serve_scale((scale * 100.0).round() as u8);
    server.set_serve_display(plan.announcement());
    report_serving(
        &server,
        report,
        plan.description(),
        served_width,
        served_height,
    )?;
    if let Some(notice) = plan.fallback_notice() {
        report(ServerNotice::Message(notice));
    }
    let target = Mutex::new(InputTarget::Display(DisplayPlacement {
        served_width,
        served_height,
        ..capture.placement
    }));
    // Viewers that logged in may choose one app window instead, from
    // pictures of the windows.
    if app_window::supported() {
        server.offer_window_previews();
        server.set_serve_window(None);
    }
    // Remote input is injected on its own thread so it never waits for a
    // frame to be captured or copied.
    let remote_clipboard_sequence = AtomicU32::new(0);
    thread::scope(|scope| {
        // A thread that fails to spawn stops the ones already running.
        let stop_on_error = |error| {
            shutdown.store(true, Ordering::Release);
            server.stop();
            error
        };
        let listener_thread = thread::Builder::new()
            .name("topvnc-rfb-listener".into())
            .spawn_scoped(scope, || {
                if let Err(error) = server.run() {
                    report(ServerNotice::Message(format!(
                        "VNC listener stopped: {error}"
                    )));
                }
            })
            .map_err(stop_on_error)?;
        let input_thread = thread::Builder::new()
            .name("topvnc-input".into())
            .spawn_scoped(scope, || {
                enable_thread_dpi_awareness();
                run_input(
                    &server,
                    &target,
                    &remote_clipboard_sequence,
                    shutdown,
                    report,
                )
            })
            .map_err(stop_on_error)?;

        // Sound is extra: without it, the desktop is still served.
        let audio = server.audio();
        let audio_thread = thread::Builder::new()
            .name("topvnc-host-audio".into())
            .spawn_scoped(scope, move || {
                crate::host_audio::run(&audio, shutdown, &|message| {
                    report(ServerNotice::Message(message))
                })
            })
            .inspect_err(|error| {
                report(ServerNotice::Message(format!(
                    "No sound is offered to viewers: {error}"
                )))
            })
            .ok();

        let result = serve_desktop(
            &server,
            follower,
            scale,
            mouse,
            capture,
            framebuffer,
            served,
            &target,
            &remote_clipboard_sequence,
            shutdown,
            report,
        );
        // Always stop viewers and drain input so no remote key or button stays
        // held, even when capture failed unrecoverably.
        shutdown.store(true, Ordering::Release);
        server.stop();
        listener_thread
            .join()
            .map_err(|_| "VNC listener thread panicked")?;
        input_thread.join().map_err(|_| "input thread panicked")?;
        if let Some(audio_thread) = audio_thread {
            audio_thread
                .join()
                .map_err(|_| "host audio thread panicked")?;
        }
        result
    })
}

/// Capture the desktop and sync the clipboard until shutdown is requested.
#[allow(clippy::too_many_arguments)]
fn serve_desktop(
    server: &VncServer,
    mut follower: DisplayFollower,
    mut scale: f32,
    mouse: MouseMode,
    capture: DesktopCapture,
    mut framebuffer: Framebuffer,
    mut served: ServedImage,
    target: &Mutex<InputTarget>,
    remote_clipboard_sequence: &AtomicU32,
    shutdown: &AtomicBool,
    report: &(dyn Fn(ServerNotice) + Sync),
) -> Result<(), Box<dyn Error>> {
    let mut damage = Vec::new();
    let mut clipboard_sequence = unsafe { GetClipboardSequenceNumber() };
    match read_system_clipboard() {
        Ok(text) => server.set_clipboard_text(&text)?,
        Err(error) => report(ServerNotice::Message(format!(
            "Could not read the initial system clipboard: {error}"
        ))),
    }
    let backend = capture.backend;
    let mut capture = Some(capture);
    let mut retry_delay = CAPTURE_RETRY_MIN;
    let mut next_retry = Instant::now();
    let mut last_capture_error = String::new();
    let mut last_layout_check = Instant::now();
    let mut connections = 0;
    let mut pointer_mode = PointerModeHint::default();
    let mut outage = CaptureOutage::default();
    // The picture the stopped capture served, which viewers still see.
    let mut previous_picture: Option<CapturePicture> = None;
    // The app window served instead of a display. It stays chosen when it is
    // minimized, closes, or cannot be captured: only a viewer's request goes
    // back to showing the whole desktop.
    let mut window: Option<ServedApp> = None;
    let mut windows = WindowDirectory::default();
    let mut list_requested = false;
    let mut listed: Option<Instant> = None;
    let mut pictures = WindowPictures::default();
    let set_target = |next: InputTarget| {
        target
            .lock()
            .map(|mut target| *target = next)
            .map_err(|_| "input target lock poisoned")
    };
    while !shutdown.load(Ordering::Acquire) {
        if let Some(app) = &mut window {
            let state = app.served();
            server.set_serve_window(Some(state));
            match app.capture_status(state.state) {
                CaptureStatus::Live => outage.resumed(),
                status => outage.failed(status, Instant::now()),
            }
        } else if capture.is_none() {
            outage.stopped(Instant::now());
        }
        // Viewers keep the last picture while capture is stopped; tell them
        // why once it lasts, and that it is live again once it resumes.
        server.set_capture_status(outage.status(Instant::now()));
        server.set_relative_pointer(match mouse {
            // Games that turn the camera with the mouse hide the cursor;
            // ask viewers for relative motion while it stays hidden. Another
            // app than the one served may hide it, too.
            MouseMode::Auto => {
                let elsewhere = window.as_ref().is_some_and(|app| !app.key.is_in_front());
                pointer_mode.update(elsewhere || cursor_showing(), Instant::now())
            }
            MouseMode::Relative => true,
            MouseMode::Absolute => false,
        });
        let current_connections = server.active_connections();
        if current_connections != connections {
            connections = current_connections;
            report(ServerNotice::Connections(connections));
        }
        let current_sequence = unsafe { GetClipboardSequenceNumber() };
        if current_sequence != clipboard_sequence {
            clipboard_sequence = current_sequence;
            // Text a viewer just set was already sent to every viewer.
            if current_sequence != remote_clipboard_sequence.load(Ordering::Acquire) {
                match read_system_clipboard() {
                    Ok(text) => {
                        if let Err(error) = server.set_clipboard_text(&text) {
                            report(ServerNotice::Message(format!(
                                "Could not publish local clipboard text: {error}"
                            )));
                        }
                    }
                    Err(error) => report(ServerNotice::Message(format!(
                        "Could not read the system clipboard: {error}"
                    ))),
                }
            }
        }

        list_requested |= server.take_window_list_request();
        if list_requested && listed.is_none_or(|at| at.elapsed() >= WINDOW_LIST_INTERVAL) {
            list_requested = false;
            listed = Some(Instant::now());
            let serving = window.as_ref().map(|app| app.id);
            server.set_window_list(&windows.list(app_window::open_windows(), serving));
        }
        // Only windows from the last list can be pictured, and minimized
        // ones have no picture.
        let mut published = Vec::new();
        for id in server.take_window_preview_requests() {
            let shown = windows
                .find(id)
                .map(|(key, _)| key)
                .filter(|key| key.state() == WindowState::Live);
            match shown.map(|key| pictures.request(id, key)) {
                Some(Ok(())) => {}
                Some(Err(_)) | None => published.push((id, None)),
            }
        }
        published.extend(pictures.finished());
        for (id, picture) in published {
            let picture = picture
                .as_ref()
                .map(|(size, jpeg)| (*size, jpeg.as_slice()));
            if let Err(error) = server.set_window_preview(id, picture) {
                report(ServerNotice::Message(format!(
                    "Could not send a picture of a window: {error}"
                )));
            }
        }

        // Viewers share one choice of display or app window; the last
        // request wins.
        let mut change = DisplayChange::None;
        match server.take_source_request() {
            None => {}
            Some(SourceRequest::Display(request)) => {
                let before = follower.selection();
                change = follower.request(request, attached_areas);
                let leaves_window = window.take().is_some();
                if leaves_window {
                    server.set_serve_window(None);
                    // No display was captured meanwhile.
                    change = DisplayChange::Restart;
                }
                if leaves_window || follower.selection() != before {
                    report(ServerNotice::Message(format!(
                        "A viewer asked for {}.",
                        follower.selection()
                    )));
                }
            }
            Some(SourceRequest::Window(id)) => {
                // The window may have closed since it was listed.
                let chosen = windows
                    .find(id)
                    .filter(|(key, _)| key.state() != WindowState::Closed)
                    .map(|(key, app)| (key, app.to_owned()));
                let serving = window
                    .as_ref()
                    .is_some_and(|app| app.id == id && app.capture.is_some());
                if let Some((key, _)) = chosen.as_ref().filter(|_| serving) {
                    key.show();
                } else if let Some((key, app)) = chosen {
                    match ServedApp::open(id, key) {
                        Ok(opened) => {
                            let (width, height) = served.size(&framebuffer);
                            set_target(InputTarget::Window {
                                key,
                                served: (width, height),
                            })?;
                            window = Some(opened);
                            windows.set_capture_failed(id, false);
                            // The display is not captured meanwhile. Viewers
                            // will need its whole picture again.
                            if let Some(picture) =
                                capture.take().and_then(DesktopCapture::into_picture)
                            {
                                previous_picture = Some(picture);
                            }
                            if let Some(picture) = &mut previous_picture {
                                picture.pending = vec![picture.image.bounds()];
                            }
                            follower.stopped();
                            report(ServerNotice::Message(format!(
                                "A viewer asked for a window of {app}. Viewers see only that \
                                 window."
                            )));
                            continue;
                        }
                        Err(error) => {
                            // Viewers keep what they see, and the next list
                            // marks the window.
                            windows.set_capture_failed(id, true);
                            list_requested = true;
                            report(ServerNotice::Message(format!(
                                "A viewer asked for a window of {app}, which could not be \
                                 captured: {error}"
                            )));
                        }
                    }
                }
            }
        }
        // Plugging, unplugging, or choosing another primary display does not
        // always interrupt Desktop Duplication, so compare the layout too.
        if change != DisplayChange::Restart
            && capture.is_some()
            && last_layout_check.elapsed() >= LAYOUT_CHECK_INTERVAL
        {
            last_layout_check = Instant::now();
            change = match follower.layout_read(monitor_layout(), attached_areas) {
                DisplayChange::None => change,
                DisplayChange::Restart => {
                    report(ServerNotice::Message(format!(
                        "The display layout changed; restarting capture of {}.",
                        follower.selection()
                    )));
                    DisplayChange::Restart
                }
                renumbered => renumbered,
            };
        }
        match change {
            DisplayChange::None => {}
            DisplayChange::Renumbered => {
                if let Some(plan) = follower.plan() {
                    server.set_serve_display(plan.announcement());
                    if let Some(notice) = plan.fallback_notice() {
                        report(ServerNotice::Message(notice));
                    }
                }
            }
            DisplayChange::Restart => {
                // A display can be duplicated once per process; stop first.
                outage.stopped(Instant::now());
                if let Some(picture) = capture.take().and_then(DesktopCapture::into_picture) {
                    previous_picture = Some(picture);
                }
                follower.stopped();
                next_retry = Instant::now();
                retry_delay = CAPTURE_RETRY_MIN;
            }
        }

        damage.clear();
        if let Some(app) = &mut window {
            match app.next_frame(&mut framebuffer, &mut damage) {
                Ok(false) => {}
                Ok(true) => {
                    let size = (framebuffer.width() as u16, framebuffer.height() as u16);
                    served = ServedImage::new(size, scale)?;
                    let (width, height) = served.size(&framebuffer);
                    set_target(InputTarget::Window {
                        key: app.key,
                        served: (width, height),
                    })?;
                    report(ServerNotice::Resized { width, height });
                }
                // A window that closed is no failure; viewers see its state.
                Err(_) if app.key.state() == WindowState::Closed => {}
                Err(error) => report(ServerNotice::Message(format!(
                    "Capture of the app window paused: {error}"
                ))),
            }
        } else if let Some(active) = &capture {
            if let Err(error) = active.next_frame(framebuffer.pixels_mut(), &mut damage) {
                // Desktop switches (UAC, lock screen), mode changes, unplugged
                // displays, and driver resets all invalidate duplication; keep
                // serving the last image and recreate capture.
                report(ServerNotice::Message(format!(
                    "Desktop capture paused: {error}"
                )));
                last_capture_error = error.to_string();
                if let Some(picture) = capture.take().and_then(DesktopCapture::into_picture) {
                    previous_picture = Some(picture);
                }
                follower.stopped();
                next_retry = Instant::now() + retry_delay;
                continue;
            }
        } else {
            if Instant::now() < next_retry {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            // Capture stops when the desktop switches, as to the lock
            // screen; the agent duplicates the one that receives input now.
            if let Err(error) = follow_input_desktop()
                && error != last_capture_error
            {
                report(ServerNotice::Message(error.clone()));
                last_capture_error = error;
            }
            match start_capture(&mut follower, previous_picture.as_ref(), backend) {
                Ok((recreated, plan)) => {
                    if recreated.uses_graphics_capture {
                        report(ServerNotice::Message(
                            "At least one shared display uses Windows Graphics Capture.".into(),
                        ));
                    }
                    previous_picture = None;
                    let size = (recreated.placement.width, recreated.placement.height);
                    if size != (framebuffer.width() as u16, framebuffer.height() as u16) {
                        framebuffer = Framebuffer::new(size.0, size.1)?;
                        served = ServedImage::new(size, scale)?;
                        let (width, height) = served.size(&framebuffer);
                        report(ServerNotice::Resized { width, height });
                    }
                    let (served_width, served_height) = served.size(&framebuffer);
                    set_target(InputTarget::Display(DisplayPlacement {
                        served_width,
                        served_height,
                        ..recreated.placement
                    }))?;
                    server.set_serve_display(plan.announcement());
                    report(ServerNotice::Message(
                        plan.fallback_notice()
                            .unwrap_or_else(|| format!("Serving {}.", plan.description())),
                    ));
                    capture = Some(recreated);
                    outage.resumed();
                    server.set_capture_status(CaptureStatus::Live);
                    retry_delay = CAPTURE_RETRY_MIN;
                    last_capture_error.clear();
                    last_layout_check = Instant::now();
                }
                Err(error) => {
                    outage.failed(capture_failure_status(error.as_ref()), Instant::now());
                    let message = error.to_string();
                    if message != last_capture_error {
                        report(ServerNotice::Message(format!(
                            "Desktop capture unavailable, retrying: {message}"
                        )));
                        last_capture_error = message;
                    }
                    next_retry = Instant::now() + retry_delay;
                    retry_delay = (retry_delay * 2).min(CAPTURE_RETRY_MAX);
                }
            }
            continue;
        }
        let requested_scale = f32::from(server.requested_serve_scale()) / 100.0;
        let scale_changed = requested_scale != scale;
        if scale_changed {
            scale = requested_scale;
            let size = (framebuffer.width() as u16, framebuffer.height() as u16);
            served = ServedImage::new(size, scale)?;
            let (width, height) = served.size(&framebuffer);
            match &mut *target.lock().map_err(|_| "input target lock poisoned")? {
                InputTarget::Display(placement) => {
                    placement.served_width = width;
                    placement.served_height = height;
                }
                InputTarget::Window { served, .. } => *served = (width, height),
            }
            report(ServerNotice::Resized { width, height });
        }
        if scale_changed {
            damage.clear();
            damage.push(Rect::new(
                0,
                0,
                framebuffer.width() as i32,
                framebuffer.height() as i32,
            ));
        }
        if !damage.is_empty() {
            served.update(&framebuffer, &damage);
            if !served.regions.is_empty() {
                server.update_framebuffer_regions(served.image(&framebuffer), &served.regions)?;
                server.set_serve_scale((scale * 100.0).round() as u8);
            }
        }
    }
    Ok(())
}

fn damage_rect(rect: &Rect) -> DamageRect {
    DamageRect {
        x: rect.left as u16,
        y: rect.top as u16,
        width: (rect.right - rect.left) as u16,
        height: (rect.bottom - rect.top) as u16,
    }
}

/// Run capture and input on the desktop that receives input, for the host
/// agent running as SYSTEM. `secure_attention` is called when a viewer
/// presses Ctrl+Alt+Delete.
pub fn follow_input_desktops(secure_attention: fn()) {
    let _ = SECURE_ATTENTION.set(secure_attention);
    FOLLOW_INPUT_DESKTOP.store(true, Ordering::Release);
}

/// In the host agent, move the calling thread to the desktop that receives
/// input, such as Winlogon for the lock screen. Only SYSTEM can open the
/// secure desktops. Returns whether the thread moved; does nothing outside
/// the agent.
fn follow_input_desktop() -> Result<bool, String> {
    /// One handle per desktop name, opened once and kept: a thread's
    /// desktop handle cannot be closed while the thread uses it.
    static DESKTOPS: Mutex<Vec<(String, usize)>> = Mutex::new(Vec::new());
    if !FOLLOW_INPUT_DESKTOP.load(Ordering::Acquire) {
        return Ok(false);
    }
    let input = unsafe { OpenInputDesktop(0, 0, GENERIC_ALL) };
    if input.is_null() {
        return Err(format!(
            "could not open the desktop that receives input: {}",
            std::io::Error::last_os_error()
        ));
    }
    let name = desktop_name(input);
    let current = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
    if name.is_some() && name == desktop_name(current) {
        unsafe { CloseDesktop(input) };
        return Ok(false);
    }
    let desktop = match (name, DESKTOPS.lock()) {
        (Some(name), Ok(mut desktops)) => match desktops.iter().find(|(known, _)| *known == name) {
            Some(&(_, handle)) => {
                unsafe { CloseDesktop(input) };
                handle as HDESK
            }
            None => {
                desktops.push((name, input as usize));
                input
            }
        },
        // Unnamed desktops are not cached; this handle stays open.
        _ => input,
    };
    if unsafe { SetThreadDesktop(desktop) } == 0 {
        return Err(format!(
            "could not switch to the desktop that receives input: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(true)
}

/// Whether the lock screen or an administrator prompt is shown instead of
/// the desktop with the app windows. Only the host agent may open it.
fn secure_desktop_shown() -> bool {
    let input = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if input.is_null() {
        return true;
    }
    let name = desktop_name(input);
    unsafe { CloseDesktop(input) };
    name.is_some_and(|name| name.eq_ignore_ascii_case("Winlogon"))
}

/// A desktop's name, such as `Default` or `Winlogon`.
fn desktop_name(desktop: HDESK) -> Option<String> {
    if desktop.is_null() {
        return None;
    }
    let mut name = [0u16; 256];
    let mut needed = 0;
    let read = unsafe {
        GetUserObjectInformationW(
            desktop,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
            &mut needed,
        )
    };
    (read != 0).then(|| device_name(&name))
}

/// Make this thread see physical pixels without changing the DPI awareness of
/// windows created on other threads.
fn enable_thread_dpi_awareness() {
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn enable_dpi_awareness() {
    unsafe {
        // Fails when a manifest already chose an awareness mode; keep that one.
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
            SetProcessDPIAware();
        }
    }
}

/// Keeps input away from windows viewers do not see while an app window is
/// served.
#[derive(Default)]
struct WindowInput {
    served: Option<WindowKey>,
    anchor: DragAnchor,
    /// Also follows the buttons while a display is served: a press that was
    /// dropped must not appear when viewers switch to one.
    presses: PressFilter,
    /// The last press was dropped because it would have reached another
    /// window. Motion still works then, but is no sign that input does.
    refused: bool,
}

impl WindowInput {
    fn follow(&mut self, target: InputTarget) {
        let served = match target {
            InputTarget::Display(_) => None,
            InputTarget::Window { key, .. } => Some(key),
        };
        if served != self.served {
            self.served = served;
            self.anchor.reset();
            self.refused = false;
        }
    }

    /// Whether a press reaches the window; `reaches` may bring it to the
    /// front. Viewers already see why a hidden or closed one takes none.
    fn admit(&mut self, key: WindowKey, reaches: impl FnOnce() -> bool) -> bool {
        if key.state() != WindowState::Live {
            return false;
        }
        self.refused = !reaches();
        !self.refused
    }

    /// The buttons of an event that may be injected with the pointer at
    /// `point`, if that is known.
    fn buttons(
        &mut self,
        client_id: u64,
        buttons: u16,
        key: WindowKey,
        point: impl FnOnce() -> Option<(i32, i32)>,
        in_front: bool,
    ) -> u16 {
        const WHEEL: u16 =
            BUTTON_WHEEL_UP | BUTTON_WHEEL_DOWN | BUTTON_WHEEL_LEFT | BUTTON_WHEEL_RIGHT;
        let mut presses = std::mem::take(&mut self.presses);
        let admitted = presses.filter(client_id, buttons, |pressed| {
            self.admit(key, || {
                point()
                    .is_some_and(|point| key.admit_pointer(point, in_front || pressed & WHEEL != 0))
            })
        });
        self.presses = presses;
        admitted
    }

    /// Inject a pointer event at pixel (`x`, `y`) of the window's picture.
    fn pointer(
        &mut self,
        input: &mut RemoteInputState<KeyIdentity>,
        (key, served): (WindowKey, (u16, u16)),
        client_id: u64,
        buttons: u16,
        position: (u16, u16),
    ) -> std::io::Result<bool> {
        let area = key.live_area();
        let point = area.map(|area| self.anchor.place(position, served, area));
        let buttons = self.buttons(client_id, buttons, key, || point, false);
        let transition = input.pointer_event(client_id, buttons);
        if let (Some(area), Some(point)) = (area, point) {
            self.anchor.hold(transition.buttons != 0, area);
            inject_pointer(point, transition)
        } else {
            // Nothing to point at, but held buttons can be released.
            self.anchor.reset();
            send_inputs(&change_inputs(transition))
        }
    }

    /// Inject relative motion, as games use it. The pointer is where the
    /// game keeps it, so it is moved before a press is judged.
    fn relative_pointer(
        &mut self,
        input: &mut RemoteInputState<KeyIdentity>,
        key: WindowKey,
        client_id: u64,
        buttons: u16,
        (dx, dy): (i32, i32),
    ) -> std::io::Result<bool> {
        let moved = if key.state() == WindowState::Live {
            inject_relative_pointer(dx, dy, PointerTransition::default())
        } else {
            Ok(false)
        };
        let buttons = self.buttons(client_id, buttons, key, cursor_position, true);
        let transition = input.pointer_event(client_id, buttons);
        let changed = send_inputs(&change_inputs(transition))?;
        Ok(moved? || changed)
    }
}

/// Where the pointer is on the desktop.
fn cursor_position() -> Option<(i32, i32)> {
    let mut point = POINT::default();
    (unsafe { GetCursorPos(&mut point) } != 0).then_some((point.x, point.y))
}

fn run_input(
    server: &VncServer,
    target: &Mutex<InputTarget>,
    remote_clipboard_sequence: &AtomicU32,
    shutdown: &AtomicBool,
    report: &(dyn Fn(ServerNotice) + Sync),
) {
    let mut input = InputReleaseGuard(RemoteInputState::default());
    let mut rejection = InputRejection::default();
    // When the app in front was last checked; throttles the checks made
    // while input is rejected, such as on every rejected mouse movement.
    let mut foreground_checked: Option<Instant> = None;
    let mut desktop_checked: Option<Instant> = None;
    let mut window = WindowInput::default();
    while !shutdown.load(Ordering::Acquire) {
        let event = match server.recv_event_timeout(INPUT_POLL_INTERVAL) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => {
                // Viewers told that an elevated app blocks input learn when
                // it is no longer in front, without first trying input.
                if rejection.blocked_by_elevated_app()
                    && foreground_checked
                        .is_none_or(|at| at.elapsed() >= INPUT_DESKTOP_CHECK_INTERVAL)
                {
                    foreground_checked = Some(Instant::now());
                    if let Some(status) = rejection.foreground_changed(foreground_app().as_ref()) {
                        server.set_input_status(status);
                    }
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        // Input goes to this thread's desktop; follow the lock screen. A
        // failure is retried at the next check and shows as rejected input.
        if rejection.rejected()
            || desktop_checked.is_none_or(|at| at.elapsed() >= INPUT_DESKTOP_CHECK_INTERVAL)
        {
            desktop_checked = Some(Instant::now());
            let _ = follow_input_desktop();
        }
        let mut injection = Ok(false);
        let Ok(target) = target.lock().map(|target| *target) else {
            break;
        };
        window.follow(target);
        match event {
            ClientEvent::Key {
                client_id,
                keysym,
                down,
            } => {
                let key = windows_key_identity(keysym);
                let secure_attention = SECURE_ATTENTION
                    .get()
                    .filter(|_| down && is_secure_attention(key, input.0.held_keys()));
                if let Some(request) = secure_attention {
                    // Injected Ctrl+Alt+Delete does nothing; the service
                    // starts it. Delete is not pressed, so not released.
                    request();
                } else {
                    // Releases are always delivered; those of dropped
                    // presses have nothing to release.
                    let admitted = match target {
                        InputTarget::Window { key: served, .. } if down => {
                            window.admit(served, || served.admit_keys())
                        }
                        _ => true,
                    };
                    if admitted && input.0.key_event(client_id, key, down) {
                        injection = inject_key(key, down);
                    }
                }
            }
            ClientEvent::Pointer {
                client_id,
                buttons,
                x,
                y,
            } => {
                injection = match target {
                    InputTarget::Display(placement) => {
                        let buttons = window.presses.filter(client_id, buttons, |_| true);
                        let transition = input.0.pointer_event(client_id, buttons);
                        inject_pointer(placement.point(x, y), transition)
                    }
                    InputTarget::Window { key, served } => {
                        window.pointer(&mut input.0, (key, served), client_id, buttons, (x, y))
                    }
                };
            }
            ClientEvent::RelativePointer {
                client_id,
                buttons,
                dx,
                dy,
            } => {
                injection = match target {
                    InputTarget::Display(_) => {
                        let buttons = window.presses.filter(client_id, buttons, |_| true);
                        let transition = input.0.pointer_event(client_id, buttons);
                        inject_relative_pointer(dx, dy, transition)
                    }
                    InputTarget::Window { key, .. } => {
                        window.relative_pointer(&mut input.0, key, client_id, buttons, (dx, dy))
                    }
                };
            }
            ClientEvent::ClientDisconnected { client_id } => {
                window.presses.disconnect(client_id);
                let (released, previous, buttons) = input.0.disconnect(client_id);
                for key in released {
                    injection = inject_key(key, false).and(injection);
                }
                injection = send_inputs(&button_inputs(previous, buttons)).and(injection);
            }
            ClientEvent::ClipboardText { client_id, text } => {
                match set_system_clipboard(&text) {
                    Ok(sequence) => remote_clipboard_sequence.store(sequence, Ordering::Release),
                    Err(error) => report(ServerNotice::Message(format!(
                        "Could not update the system clipboard: {error}"
                    ))),
                }
                if let Err(error) = server.relay_clipboard_text(client_id, &text) {
                    report(ServerNotice::Message(format!(
                        "Could not notify other VNC clients about clipboard text: {error}"
                    )));
                }
            }
        }
        if window.refused {
            injection = injection.and(Err(std::io::Error::other(
                "another window is in front of the one viewers see",
            )));
        }
        // Report each new cause without flooding the UI on mouse motion. A
        // rejection must remain visible until an actual injection succeeds.
        match injection {
            Err(error) => {
                // Viewers that think input works are told at once.
                if rejection.announced_accepted()
                    || foreground_checked
                        .is_none_or(|at| at.elapsed() >= INPUT_DESKTOP_CHECK_INTERVAL)
                {
                    foreground_checked = Some(Instant::now());
                    let app = foreground_app();
                    let (status, new_cause) = rejection.failed(app.as_ref());
                    if let Some(status) = status {
                        server.set_input_status(status);
                    }
                    if new_cause {
                        let elevated = app.as_ref().is_some_and(|app| app.elevated);
                        report(ServerNotice::Message(if window.refused && !elevated {
                            WINDOW_REFUSED.into()
                        } else {
                            rejection_message(&error, app.as_ref())
                        }));
                    }
                }
            }
            Ok(true) => {
                let (status, resumed) = rejection.succeeded();
                if let Some(status) = status {
                    server.set_input_status(status);
                }
                if resumed {
                    report(ServerNotice::Message(
                        "Remote input injection resumed.".into(),
                    ));
                }
            }
            Ok(false) => {}
        }
    }
}

/// The app that owns the window in front, as far as this process can tell.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ForegroundApp {
    /// Its executable's file name, such as `Taskmgr.exe`.
    name: Option<String>,
    /// It runs at a higher integrity level than this process, as apps
    /// started as administrator do. Windows then rejects all of this
    /// process's input, including clicks on other windows, while it is in
    /// front (User Interface Privilege Isolation).
    elevated: bool,
}

/// What viewers and the host have been told about rejected input.
#[derive(Debug, Default)]
struct InputRejection {
    /// The status viewers were last told.
    announced: InputStatus,
    /// While input is rejected: the cause last reported to the host.
    reported: Option<(InputStatus, Option<String>)>,
}

impl InputRejection {
    fn rejected(&self) -> bool {
        self.reported.is_some()
    }

    fn blocked_by_elevated_app(&self) -> bool {
        self.announced == InputStatus::BlockedByElevatedApp
    }

    fn announced_accepted(&self) -> bool {
        self.announced == InputStatus::Accepted
    }

    /// Windows rejected input while `app` was in front. Returns the status
    /// to tell viewers if it changed, and whether the cause is new to the
    /// host.
    fn failed(&mut self, app: Option<&ForegroundApp>) -> (Option<InputStatus>, bool) {
        let status = rejection_status(app);
        let cause = Some((status, app.and_then(|app| app.name.clone())));
        let new_cause = self.reported != cause;
        self.reported = cause;
        (self.announce(status), new_cause)
    }

    /// Windows accepted input. Returns the status to tell viewers if it
    /// changed, and whether input had been rejected.
    fn succeeded(&mut self) -> (Option<InputStatus>, bool) {
        let resumed = self.reported.take().is_some();
        (self.announce(InputStatus::Accepted), resumed)
    }

    /// While viewers are told an elevated app blocks input, `app` is in
    /// front. Once that is no longer an elevated app, viewers are told
    /// input works again; the host is told when input actually succeeds.
    fn foreground_changed(&mut self, app: Option<&ForegroundApp>) -> Option<InputStatus> {
        if !self.blocked_by_elevated_app() || app.is_some_and(|app| app.elevated) {
            return None;
        }
        // A different cause, such as the lock screen, is learned from the
        // next rejected input.
        self.announce(InputStatus::Accepted)
    }

    fn announce(&mut self, status: InputStatus) -> Option<InputStatus> {
        (self.announced != status).then(|| {
            self.announced = status;
            status
        })
    }
}

fn rejection_status(app: Option<&ForegroundApp>) -> InputStatus {
    if app.is_some_and(|app| app.elevated) {
        InputStatus::BlockedByElevatedApp
    } else {
        InputStatus::Rejected
    }
}

/// What the host is told when input would reach a window viewers do not see.
const WINDOW_REFUSED: &str = "Dropped remote input: another window covers the app window viewers \
     see and could not be moved behind it, for example because it always stays on top. Move that \
     window, or choose a display in the viewer.";

/// What the host is told when Windows rejects input while `app` is in front.
fn rejection_message(error: &std::io::Error, app: Option<&ForegroundApp>) -> String {
    match app {
        Some(app) if app.elevated => {
            let name = app.name.as_deref().map_or_else(
                || "An app with more privileges than this server".to_owned(),
                |name| format!("{name}, which has more privileges than this server,"),
            );
            // A server running as administrator is blocked only by apps
            // above that, such as ones running as SYSTEM.
            let remedy = if elevation::is_elevated() {
                "install the TopVNC Host service"
            } else {
                "start the server again and approve the administrator prompt, or install the \
                 TopVNC Host service"
            };
            format!(
                "Windows rejected remote input: {name} is in front, for example because it runs \
                 as administrator, as Task Manager does. Windows blocks all remote input, \
                 including clicks on other windows, until that app closes or someone at this \
                 computer brings another window to the front. To control such apps remotely, \
                 {remedy}. ({error})"
            )
        }
        _ => format!(
            "Windows rejected remote input: {error}. Check whether the foreground app is \
             elevated or the desktop is locked; reconnecting the viewer does not change \
             Windows input permissions."
        ),
    }
}

/// The app that owns the window in front, or `None` when no window is in
/// front, such as while the secure desktop is shown.
fn foreground_app() -> Option<ForegroundApp> {
    let window = unsafe { GetForegroundWindow() };
    if window.is_null() {
        return None;
    }
    let mut process_id = 0;
    if unsafe { GetWindowThreadProcessId(window, &mut process_id) } == 0 || process_id == 0 {
        return None;
    }
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id) };
    if process.is_null() {
        // Even this limited access is refused only for processes more
        // privileged than this one, such as protected processes.
        let denied = unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
        return Some(ForegroundApp {
            name: None,
            elevated: denied,
        });
    }
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    Some(ForegroundApp {
        name: process_file_name(process.as_raw_handle()),
        elevated: runs_above(
            integrity_level(unsafe { GetCurrentProcess() }),
            integrity_level(process.as_raw_handle()),
        ),
    })
}

/// Whether a process at `other` integrity runs above one at `own`. A
/// process whose token this one may not read is treated as more privileged.
fn runs_above(own: Result<u32, u32>, other: Result<u32, u32>) -> bool {
    match (own, other) {
        (Ok(own), Ok(other)) => other > own,
        (_, Err(error)) => error == ERROR_ACCESS_DENIED,
        (Err(_), Ok(_)) => false,
    }
}

/// The mandatory integrity level of `process`'s token, such as
/// `0x2000` (medium) or `0x3000` (high, as administrator), or the Windows
/// error.
fn integrity_level(process: HANDLE) -> Result<u32, u32> {
    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(unsafe { GetLastError() });
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    // A label and a SID of at most 68 bytes; `u64` keeps the pointer aligned.
    let mut buffer = [0u64; 16];
    let mut needed = 0;
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenIntegrityLevel,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut needed,
        )
    } == 0
    {
        return Err(unsafe { GetLastError() });
    }
    let label = unsafe { &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>() };
    let count = unsafe { *GetSidSubAuthorityCount(label.Label.Sid) };
    if count == 0 {
        return Err(0);
    }
    Ok(unsafe { *GetSidSubAuthority(label.Label.Sid, u32::from(count) - 1) })
}

/// The executable file name of `process`, such as `Taskmgr.exe`.
fn process_file_name(process: HANDLE) -> Option<String> {
    let mut path = [0u16; 1024];
    let mut length = path.len() as u32;
    if unsafe {
        QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut length)
    } == 0
    {
        return None;
    }
    let path = String::from_utf16_lossy(path.get(..length as usize)?);
    path.rsplit('\\')
        .next()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// Releases every remotely held key and button when the input thread exits.
struct InputReleaseGuard(RemoteInputState<KeyIdentity>);

impl Drop for InputReleaseGuard {
    fn drop(&mut self) {
        let (keys, buttons) = self.0.release_all();
        for key in keys {
            let _ = inject_key(key, false);
        }
        let _ = send_inputs(&button_inputs(buttons, 0));
    }
}

fn send_inputs(inputs: &[INPUT]) -> std::io::Result<bool> {
    if inputs.is_empty() {
        return Ok(false);
    }
    let (sent, error) = unsafe {
        SetLastError(0);
        let sent = SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        );
        (sent, GetLastError())
    };
    input_injection_result(inputs.len(), sent, error)
}

fn input_injection_result(expected: usize, sent: u32, error: u32) -> std::io::Result<bool> {
    if sent as usize == expected {
        return Ok(expected != 0);
    }
    // UIPI rejection can leave last-error at zero; do not call it success.
    Err(std::io::Error::other(format!(
        "SendInput accepted {sent}/{expected} events (Windows error {error}; \
         Windows may block injection without providing an error code)"
    )))
}

fn keyboard_input(vk: u16, scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn mouse_input(dx: i32, dy: i32, data: i32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn inject_key(key: KeyIdentity, down: bool) -> std::io::Result<bool> {
    let key_up = if down { 0 } else { KEYEVENTF_KEYUP };
    match key {
        KeyIdentity::Virtual(VirtualKey { code, extended }) => {
            // Scan codes let games that read raw input or DirectInput see the key.
            let scan = unsafe { MapVirtualKeyW(u32::from(code), MAPVK_VK_TO_VSC) } as u16;
            let extended = if extended { KEYEVENTF_EXTENDEDKEY } else { 0 };
            send_inputs(&[keyboard_input(code, scan, extended | key_up)])
        }
        KeyIdentity::Unicode(keysym) => {
            let Some((first, second)) = unicode_key_units(keysym) else {
                return Ok(false);
            };
            let unit = |unit| keyboard_input(0, unit, KEYEVENTF_UNICODE | key_up);
            match (second, down) {
                (None, _) => send_inputs(&[unit(first)]),
                (Some(second), true) => send_inputs(&[unit(first), unit(second)]),
                (Some(second), false) => send_inputs(&[unit(second), unit(first)]),
            }
        }
    }
}

fn button_inputs(previous: u16, next: u16) -> Vec<INPUT> {
    [
        (BUTTON_LEFT, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        (
            BUTTON_MIDDLE,
            MOUSEEVENTF_MIDDLEDOWN,
            MOUSEEVENTF_MIDDLEUP,
            0,
        ),
        (BUTTON_RIGHT, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        (BUTTON_BACK, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON1),
        (BUTTON_FORWARD, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON2),
    ]
    .into_iter()
    .filter(|(mask, ..)| previous & mask != next & mask)
    .map(|(mask, down, up, data)| {
        mouse_input(
            0,
            0,
            i32::from(data),
            if next & mask != 0 { down } else { up },
        )
    })
    .collect()
}

/// Button and wheel inputs for a pointer event, after any motion.
fn change_inputs(transition: PointerTransition) -> Vec<INPUT> {
    let mut inputs = button_inputs(transition.previous, transition.buttons);
    if transition.vertical_notches != 0 {
        inputs.push(mouse_input(
            0,
            0,
            transition.vertical_notches * WHEEL_DELTA,
            MOUSEEVENTF_WHEEL,
        ));
    }
    if transition.horizontal_notches != 0 {
        inputs.push(mouse_input(
            0,
            0,
            transition.horizontal_notches * WHEEL_DELTA,
            MOUSEEVENTF_HWHEEL,
        ));
    }
    inputs
}

/// Move the pointer by (`dx`, `dy`) without `MOUSEEVENTF_ABSOLUTE`, so games
/// reading raw input receive exactly these deltas.
fn inject_relative_pointer(
    dx: i32,
    dy: i32,
    transition: PointerTransition,
) -> std::io::Result<bool> {
    let mut inputs = Vec::new();
    if (dx, dy) != (0, 0) {
        inputs.push(mouse_input(dx, dy, 0, MOUSEEVENTF_MOVE));
    }
    inputs.extend(change_inputs(transition));
    send_inputs(&inputs)
}

/// Whether the system cursor is shown. While a game hides it to turn the
/// camera with the mouse, this is false. Touch input suppresses the cursor
/// without hiding it, and failures (such as on the secure desktop) count as
/// shown.
fn cursor_showing() -> bool {
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetCursorInfo(&mut info) } == 0 {
        return true;
    }
    info.flags & CURSOR_SUPPRESSED != 0
        || (info.flags & CURSOR_SHOWING != 0 && !info.hCursor.is_null())
}

/// Scheduling for a host whose game runs in the foreground: 1 ms timer
/// resolution, no power throttling (EcoQoS would move encoding to efficiency
/// cores and stretch timed waits), and a high priority class. Restored on
/// drop. Each step is best effort.
struct HostScheduling {
    timer_period: bool,
    previous_class: u32,
}

impl HostScheduling {
    fn raise(report: &(dyn Fn(ServerNotice) + Sync)) -> Self {
        let timer_period = unsafe { timeBeginPeriod(1) } == TIMERR_NOERROR;
        let process = unsafe { GetCurrentProcess() };
        let throttling = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            // Opted out of both.
            StateMask: 0,
        };
        let unthrottled = unsafe {
            SetProcessInformation(
                process,
                ProcessPowerThrottling,
                (&throttling as *const PROCESS_POWER_THROTTLING_STATE).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            )
        } != 0;
        let previous_class = unsafe { GetPriorityClass(process) };
        let raised = unsafe { SetPriorityClass(process, HIGH_PRIORITY_CLASS) } != 0;
        if !(timer_period && unthrottled && raised) {
            report(ServerNotice::Message(
                "Could not fully raise host scheduling priority; capture and encoding may lag behind a busy game."
                    .into(),
            ));
        }
        Self {
            timer_period,
            previous_class: if raised { previous_class } else { 0 },
        }
    }
}

impl Drop for HostScheduling {
    fn drop(&mut self) {
        unsafe {
            if self.timer_period {
                timeEndPeriod(1);
            }
            if self.previous_class != 0 {
                SetPriorityClass(GetCurrentProcess(), self.previous_class);
            }
        }
    }
}

/// Move the pointer to a point on the desktop, then change its buttons.
fn inject_pointer((x, y): (i32, i32), transition: PointerTransition) -> std::io::Result<bool> {
    let (virtual_left, virtual_top, virtual_width, virtual_height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let mut inputs = vec![mouse_input(
        absolute_mouse_coordinate(x, virtual_left, virtual_width),
        absolute_mouse_coordinate(y, virtual_top, virtual_height),
        0,
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
    )];
    inputs.extend(change_inputs(transition));
    send_inputs(&inputs)
}

/// The text on the system clipboard, or empty text when it holds none.
fn read_system_clipboard() -> Result<String, Box<dyn Error>> {
    let mut opened = false;
    for _ in 0..10 {
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            opened = true;
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    if !opened {
        return Err("could not open the system clipboard".into());
    }
    let result = (|| {
        let handle = unsafe { GetClipboardData(CF_UNICODETEXT as u32) };
        if handle.is_null() {
            return Ok(String::new());
        }
        let byte_len = unsafe { GlobalSize(handle) };
        if byte_len > 2 * (MAX_CLIPBOARD_CHARS + 1) {
            return Err("system clipboard text exceeds capture limits".into());
        }
        let source = unsafe { GlobalLock(handle) };
        if source.is_null() {
            return Err("could not lock system clipboard text".into());
        }
        let words = byte_len / size_of::<u16>();
        let utf16 = unsafe { std::slice::from_raw_parts(source.cast::<u16>(), words) };
        let end = utf16.iter().position(|unit| *unit == 0).unwrap_or(words);
        let text = String::from_utf16_lossy(&utf16[..end]);
        unsafe { GlobalUnlock(handle) };
        Ok(topvnc::normalize_text(&text).into_owned())
    })();
    unsafe { CloseClipboard() };
    result
}

/// Returns the clipboard's sequence number afterwards.
fn set_system_clipboard(text: &str) -> Result<u32, Box<dyn Error>> {
    let utf16: Vec<u16> = topvnc::windows_line_endings(text)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    set_clipboard_utf16(&utf16)
}

/// Changes whenever any app writes the system clipboard.
pub fn clipboard_revision() -> u64 {
    u64::from(unsafe { GetClipboardSequenceNumber() })
}

/// The system clipboard's text for a viewer session.
pub fn read_clipboard_text() -> Result<String, String> {
    read_system_clipboard().map_err(|error| error.to_string())
}

/// Put text from the TopVNC window, such as the WEB tab's app URL or text
/// copied on the host, on the system clipboard.
pub fn copy_text(text: &str) -> Result<(), String> {
    set_system_clipboard(text)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// `utf16` ends with its NUL, as CF_UNICODETEXT requires.
fn set_clipboard_utf16(utf16: &[u16]) -> Result<u32, Box<dyn Error>> {
    let byte_len = utf16
        .len()
        .checked_mul(size_of::<u16>())
        .ok_or("clipboard text size overflow")?;
    let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) };
    if memory.is_null() {
        return Err("could not allocate clipboard memory".into());
    }
    let destination = unsafe { GlobalLock(memory) };
    if destination.is_null() {
        unsafe { GlobalFree(memory) };
        return Err("could not lock clipboard memory".into());
    }
    unsafe {
        std::ptr::copy_nonoverlapping(utf16.as_ptr().cast::<u8>(), destination.cast(), byte_len);
        GlobalUnlock(memory);
    }
    // SetClipboardData fails unless the clipboard was opened by a window.
    let owner_class = "STATIC\0".encode_utf16().collect::<Vec<_>>();
    let owner_title = "TopVNC clipboard\0".encode_utf16().collect::<Vec<_>>();
    let owner = unsafe {
        CreateWindowExW(
            0,
            owner_class.as_ptr(),
            owner_title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if owner.is_null() {
        unsafe { GlobalFree(memory) };
        return Err("could not create a clipboard owner window".into());
    }
    let mut opened = false;
    for _ in 0..10 {
        if unsafe { OpenClipboard(owner) } != 0 {
            opened = true;
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    if !opened {
        unsafe {
            GlobalFree(memory);
            DestroyWindow(owner);
        }
        return Err("could not open the system clipboard".into());
    }
    let transferred = unsafe {
        let emptied = EmptyClipboard() != 0;
        emptied && !SetClipboardData(CF_UNICODETEXT as u32, memory).is_null()
    };
    unsafe {
        CloseClipboard();
        DestroyWindow(owner);
    }
    if !transferred {
        unsafe { GlobalFree(memory) };
        return Err("could not set clipboard text".into());
    }
    Ok(unsafe { GetClipboardSequenceNumber() })
}

/// Capture of the selected displays. Each display is captured on
/// its own thread, so a display without changes never delays another, into
/// one image arranged as on the desktop. Any failure invalidates the whole
/// capture; the serving loop recreates it from scratch.
struct DesktopCapture {
    backend: CaptureBackend,
    uses_graphics_capture: bool,
    shared: Arc<CaptureShared>,
    stop: Arc<AtomicBool>,
    threads: Vec<thread::JoinHandle<()>>,
    /// The area the captured image covers on the virtual desktop.
    placement: DisplayPlacement,
}

/// The picture a stopped capture served, for a new capture of the same area.
struct CapturePicture {
    /// The desktop area it covers.
    area: Rect,
    image: DesktopImage,
    /// Regions copied into `image` that were not presented yet.
    pending: Vec<Rect>,
}

/// What capture threads hand to the serving loop.
struct CaptureShared {
    state: Mutex<CaptureState>,
    changed: Condvar,
}

impl CaptureShared {
    fn new(width: u16, height: u16, outputs: usize) -> Self {
        Self {
            state: Mutex::new(CaptureState {
                image: DesktopImage::new(width, height),
                // The first present covers areas no display fills, too.
                captured: vec![Rect::new(0, 0, i32::from(width), i32::from(height))],
                changed: false,
                first_frames_pending: outputs,
                gpu_priority_raised: true,
                pointer: PointerOwner::default(),
                error: None,
            }),
            changed: Condvar::new(),
        }
    }

    /// Before capture threads start: show `previous`, the picture a stopped
    /// capture of the same area served, until the displays present an
    /// image. Windows does not present an idle desktop, and a restart would
    /// otherwise serve black meanwhile.
    fn continue_from(&self, previous: &CapturePicture) {
        if let Ok(mut state) = self.state.lock()
            && state.image.continue_from(&previous.image)
        {
            // Viewers already have that picture, except what it had not yet
            // presented.
            state.captured.clone_from(&previous.pending);
            state.changed = !state.captured.is_empty();
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, CaptureState>, &'static str> {
        self.state.lock().map_err(|_| "capture state lock poisoned")
    }

    /// Capture stopped; the serving loop learns why.
    fn fail(&self, error: &dyn Error) {
        if let Ok(mut state) = self.state.lock() {
            state.error.get_or_insert_with(|| error.to_string());
        }
        self.changed.notify_all();
    }

    /// Wait up to one frame interval for changes.
    fn wait_for_change(&self) -> Result<MutexGuard<'_, CaptureState>, Box<dyn Error>> {
        let (mut state, _) = self
            .changed
            .wait_timeout_while(self.lock()?, FRAME_TIMEOUT, |state| {
                !state.changed && state.error.is_none()
            })
            .map_err(|_| "capture state lock poisoned")?;
        match state.error.take() {
            Some(error) => Err(error.into()),
            None => Ok(state),
        }
    }

    /// Duplication can start successfully on an output that never delivers
    /// a frame. Wait for a frame from every output before declaring it live.
    fn wait_for_first_frames(&self, timeout: Duration) -> Result<(), Box<dyn Error>> {
        match self.missing_first_frames(timeout)? {
            0 => Ok(()),
            missing => Err(format!(
                "{missing} display(s) did not deliver their first desktop image before the capture timeout"
            )
            .into()),
        }
    }

    /// How many captures have not delivered their first frame after
    /// `timeout` at the latest.
    fn missing_first_frames(&self, timeout: Duration) -> Result<usize, Box<dyn Error>> {
        let state = self.lock()?;
        let (mut state, _) = self
            .changed
            .wait_timeout_while(state, timeout, |state| {
                state.first_frames_pending != 0 && state.error.is_none()
            })
            .map_err(|_| "capture state lock poisoned")?;
        if let Some(error) = state.error.take() {
            return Err(error.into());
        }
        Ok(state.first_frames_pending)
    }
}

struct CaptureState {
    image: DesktopImage,
    /// Image regions captured since the serving loop last presented.
    captured: Vec<Rect>,
    /// The image or cursor changed since the serving loop last presented.
    changed: bool,
    /// Decremented once per output, when its first frame arrives.
    first_frames_pending: usize,
    /// Whether every capture device raised its GPU thread priority.
    gpu_priority_raised: bool,
    pointer: PointerOwner,
    /// Why a display's capture stopped; the whole capture is then recreated.
    error: Option<String>,
}

impl CaptureState {
    /// Draw what changed since the last call into `output`, pixels of the
    /// image's size, and append the regions to `damage`.
    fn present(&mut self, output: &mut [u32], damage: &mut Vec<Rect>) {
        self.image.present(&self.captured, output, damage);
        self.captured.clear();
        self.changed = false;
    }
}

/// Capture cannot start for a reason viewers are told.
#[derive(Debug)]
struct CaptureUnavailable {
    status: CaptureStatus,
    message: String,
}

impl std::fmt::Display for CaptureUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for CaptureUnavailable {}

/// What viewers are told about a capture that failed to start.
fn capture_failure_status(error: &(dyn Error + 'static)) -> CaptureStatus {
    error
        .downcast_ref::<CaptureUnavailable>()
        .map_or(CaptureStatus::Unavailable, |unavailable| unavailable.status)
}

/// Start capturing what `follower` selects, among the displays attached
/// now, and tell it what is served. `previous` is the picture the last
/// capture served; a capture of the same area shows it until its displays
/// present an image.
fn start_capture(
    follower: &mut DisplayFollower,
    previous: Option<&CapturePicture>,
    backend: CaptureBackend,
) -> Result<(DesktopCapture, DisplayPlan), Box<dyn Error>> {
    if backend == CaptureBackend::Graphics {
        if secure_desktop_shown() {
            return Err(graphics_secure_desktop());
        }
        if !app_window::supported() {
            return Err("Windows Graphics Capture is unavailable in this session".into());
        }
    }
    // Read the layout first: a change while starting is then noticed.
    let layout = monitor_layout();
    let attached = attached_outputs_in(&layout)?;
    if attached.is_empty() {
        return Err(Box::new(CaptureUnavailable {
            status: CaptureStatus::NoDisplay,
            message: "no display with a connected monitor was found".into(),
        }));
    }
    let areas = attached
        .iter()
        .map(|output| output.area.clone())
        .collect::<Vec<_>>();
    let (capture, plan) = capture_selected_or_primary(
        DisplayPlan::for_layout(follower.selection(), &areas, &layout)?,
        &areas,
        |plan| DesktopCapture::new(plan, &attached, previous, backend),
        |capture| capture.shared.wait_for_first_frames(FIRST_FRAME_TIMEOUT),
    )?;
    follower.started(plan.clone(), layout);
    Ok((capture, plan))
}

fn graphics_secure_desktop() -> Box<dyn Error> {
    Box::new(CaptureUnavailable {
        status: CaptureStatus::SecureDesktop,
        message: "Windows Graphics Capture is paused while the secure desktop is active".into(),
    })
}

/// An unplugged output can remain enumerated while duplication already
/// fails. Try the current primary before leaving viewers without capture.
fn capture_selected_or_primary<C>(
    plan: DisplayPlan,
    attached: &[DisplayArea],
    mut capture: impl FnMut(&DisplayPlan) -> Result<C, Box<dyn Error>>,
    mut ready: impl FnMut(&C) -> Result<(), Box<dyn Error>>,
) -> Result<(C, DisplayPlan), Box<dyn Error>> {
    let mut attempt = |plan: &DisplayPlan| {
        let captured = capture(plan)?;
        // Dropping a failed attempt releases its duplication before the
        // primary is tried, including when its first acquisition failed.
        ready(&captured)?;
        Ok::<_, Box<dyn Error>>(captured)
    };
    let error = match attempt(&plan) {
        Ok(captured) => return Ok((captured, plan)),
        Err(error) => error,
    };
    // A secure desktop requires the service's privileges; another output
    // cannot make it accessible.
    if capture_failure_status(error.as_ref()) == CaptureStatus::SecureDesktop {
        return Err(error);
    }
    let mut primary = DisplayPlan::new(DisplaySelection::Primary, attached)?;
    primary.incomplete = plan.incomplete;
    if primary.outputs == plan.outputs {
        return Err(error);
    }
    primary.chosen.fallback = Some(format!("could not capture {}: {error}", plan.description()));
    match attempt(&primary) {
        Ok(captured) => Ok((captured, primary)),
        Err(fallback_error) => Err(Box::new(CaptureUnavailable {
            status: capture_failure_status(fallback_error.as_ref()),
            message: format!(
                "could not capture {}: {error}; fallback to {} also failed: {fallback_error}",
                plan.description(),
                primary.description()
            ),
        })),
    }
}

/// The attached displays, for the display follower.
fn attached_areas() -> Result<Vec<DisplayArea>, String> {
    attached_outputs()
        .map(|outputs| outputs.into_iter().map(|output| output.area).collect())
        .map_err(|error| error.to_string())
}

impl DesktopCapture {
    /// Capture the displays `plan` chose from `attached`. If `previous`
    /// covers the same area, show its picture until they present an image.
    fn new(
        plan: &DisplayPlan,
        attached: &[AttachedOutput],
        previous: Option<&CapturePicture>,
        backend: CaptureBackend,
    ) -> Result<Self, Box<dyn Error>> {
        let bounds = plan.chosen.bounds;
        let width = u16::try_from(bounds.right - bounds.left)
            .map_err(|_| "display width is outside VNC limits")?;
        let height = u16::try_from(bounds.bottom - bounds.top)
            .map_err(|_| "display height is outside VNC limits")?;
        validate_capture_dimensions(width, height)?;
        let mut captures = Vec::new();
        let mut uses_graphics_capture = false;
        for (owner, &index) in plan.chosen.indices.iter().enumerate() {
            let output = attached
                .get(index)
                .ok_or("a planned display is not attached")?;
            let rect = output.area.rect;
            let origin = (
                (rect.left - bounds.left) as usize,
                (rect.top - bounds.top) as usize,
            );
            let graphics_capture = match backend {
                CaptureBackend::Automatic => output.is_hdr10() && app_window::supported(),
                CaptureBackend::Duplication => false,
                CaptureBackend::Graphics => true,
            };
            captures.push(if graphics_capture {
                if !uses_graphics_capture && secure_desktop_shown() {
                    return Err(graphics_secure_desktop());
                }
                uses_graphics_capture = true;
                DisplayCapture::Graphics {
                    output: output.clone(),
                    origin,
                }
            } else {
                DisplayCapture::Duplication(OutputCapture::new(output, owner, origin)?)
            });
        }
        let mut capture = Self {
            backend,
            uses_graphics_capture,
            shared: Arc::new(CaptureShared::new(width, height, captures.len())),
            stop: Arc::new(AtomicBool::new(false)),
            threads: Vec::new(),
            placement: DisplayPlacement {
                left: bounds.left,
                top: bounds.top,
                width,
                height,
                served_width: width,
                served_height: height,
            },
        };
        capture.continue_from(previous);
        for output in captures {
            let shared = Arc::clone(&capture.shared);
            let stop = Arc::clone(&capture.stop);
            // Dropping `capture` on a failed spawn stops the threads started.
            capture.threads.push(
                thread::Builder::new()
                    .name("topvnc-capture".into())
                    .spawn(move || capture_output(output, &shared, &stop))?,
            );
        }
        Ok(capture)
    }

    /// Wait up to one frame interval for desktop or pointer changes, then
    /// draw them into `output`, the captured-size framebuffer pixels, and
    /// append the regions that changed to `damage`.
    fn next_frame(&self, output: &mut [u32], damage: &mut Vec<Rect>) -> Result<(), Box<dyn Error>> {
        let mut state = self.shared.wait_for_change()?;
        if state.changed {
            state.present(output, damage);
        }
        Ok(())
    }

    /// The desktop area this capture covers.
    fn area(&self) -> Rect {
        let placement = &self.placement;
        Rect::new(
            placement.left,
            placement.top,
            placement.left + i32::from(placement.width),
            placement.top + i32::from(placement.height),
        )
    }

    /// Before its threads start: if `previous` covers the same area, show
    /// its picture until the displays present an image.
    fn continue_from(&self, previous: Option<&CapturePicture>) {
        if let Some(previous) = previous
            && previous.area == self.area()
        {
            self.shared.continue_from(previous);
        }
    }

    fn stop_threads(&mut self) {
        self.stop.store(true, Ordering::Release);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }

    /// Stop capturing and return the picture served, for a new capture of
    /// the same area; see [`CaptureShared::continue_from`].
    fn into_picture(mut self) -> Option<CapturePicture> {
        self.stop_threads();
        let area = self.area();
        let mut state = self.shared.state.lock().ok()?;
        let state = &mut *state;
        Some(CapturePicture {
            area,
            image: std::mem::replace(&mut state.image, DesktopImage::new(0, 0)),
            pending: std::mem::take(&mut state.captured),
        })
    }
}

impl Drop for DesktopCapture {
    fn drop(&mut self) {
        self.stop_threads();
    }
}

/// Capture one display until stopped or until its capture fails.
fn capture_output(output: DisplayCapture, shared: &CaptureShared, stop: &AtomicBool) {
    enable_thread_dpi_awareness();
    // A failure shows up as a lost duplication, which restarts capture.
    let _ = follow_input_desktop();
    let capture = |gpu_priority_raised: bool,
                   next: &mut dyn FnMut() -> Result<(), Box<dyn Error>>| {
        if !gpu_priority_raised {
            shared.lock()?.gpu_priority_raised = false;
        }
        while !stop.load(Ordering::Acquire) {
            next()?;
        }
        Ok::<_, Box<dyn Error>>(())
    };
    let result = match output {
        DisplayCapture::Duplication(mut output) => capture(output.gpu_priority_raised, &mut || {
            output.next_frame(shared)
        }),
        // The WinRT Direct3D device belongs to this thread.
        DisplayCapture::Graphics { output, origin } => {
            app_window::MonitorCapture::new(&output, origin).and_then(|mut output| {
                capture(output.gpu_priority_raised(), &mut || {
                    output.next_frame(shared)
                })
            })
        }
    };
    if let Err(error) = result {
        shared.fail(error.as_ref());
    }
}

enum DisplayCapture {
    Duplication(OutputCapture),
    Graphics {
        output: AttachedOutput,
        origin: (usize, usize),
    },
}

/// An attached display output and its place on the desktop.
#[derive(Clone)]
struct AttachedOutput {
    adapter: IDXGIAdapter1,
    output: IDXGIOutput,
    area: DisplayArea,
    rotation: DXGI_MODE_ROTATION,
}

impl AttachedOutput {
    /// The active output mode, independent of the monitor's advertised HDR capabilities.
    fn is_hdr10(&self) -> bool {
        self.output
            .cast::<IDXGIOutput6>()
            .and_then(|output| unsafe { output.GetDesc1() })
            .is_ok_and(|desc| desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
    }
}

/// Desktop Duplication of one display output.
struct OutputCapture {
    /// This display's position among the captured ones, for cursor ownership.
    owner: usize,
    /// Where this display's top-left pixel is in the captured image.
    origin: (usize, usize),
    device: ID3D11Device,
    gpu_priority_raised: bool,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    rotation: Rotation,
    source_width: u16,
    source_height: u16,
    /// The next frame with a desktop image must be copied in full.
    full_frame_pending: bool,
    /// No frame has arrived yet. Startup waits for one from each display.
    first_frame_pending: bool,
    pointer_shape: Vec<u8>,
    move_rects: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    dirty_rects: Vec<RECT>,
    source_rects: Vec<Rect>,
}

impl OutputCapture {
    fn new(
        attached: &AttachedOutput,
        owner: usize,
        origin: (usize, usize),
    ) -> Result<Self, Box<dyn Error>> {
        let rect = attached.area.rect;
        let width = u16::try_from(rect.right - rect.left)
            .map_err(|_| "display width is outside VNC limits")?;
        let height = u16::try_from(rect.bottom - rect.top)
            .map_err(|_| "display height is outside VNC limits")?;
        validate_capture_dimensions(width, height)?;
        let rotation = rotation(attached.rotation)?;
        let (source_width, source_height) = rotation.source_size(width, height);
        let adapter = &attached.adapter;
        let feature_levels = [
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE(std::ptr::null_mut()),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|error| format!("could not create the display capture device: {error}"))?;
        }
        let device = device.ok_or("Direct3D did not return a capture device")?;
        let context = context.ok_or("Direct3D did not return a device context")?;
        let gpu_priority_raised = device
            .cast::<IDXGIDevice>()
            .is_ok_and(|device| unsafe { device.SetGPUThreadPriority(7) }.is_ok());
        let output: IDXGIOutput1 = attached.output.cast()?;
        let duplication =
            unsafe { output.DuplicateOutput(&device) }.map_err(|error| -> Box<dyn Error> {
                if error.code() == E_ACCESSDENIED {
                    Box::new(CaptureUnavailable {
                        status: CaptureStatus::SecureDesktop,
                        message: format!(
                            "Windows denied access to the desktop (secure desktop or locked session): {error}"
                        ),
                    })
                } else {
                    format!("could not start Desktop Duplication: {error}").into()
                }
            })?;
        Ok(Self {
            owner,
            origin,
            device,
            gpu_priority_raised,
            context,
            duplication,
            staging: None,
            rotation,
            source_width,
            source_height,
            full_frame_pending: true,
            first_frame_pending: true,
            pointer_shape: Vec::new(),
            move_rects: Vec::new(),
            dirty_rects: Vec::new(),
            source_rects: Vec::new(),
        })
    }

    /// Wait up to one frame interval for desktop or pointer changes, and
    /// copy them into the shared image.
    fn next_frame(&mut self, shared: &CaptureShared) -> Result<(), Box<dyn Error>> {
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        if let Err(error) = unsafe {
            self.duplication
                .AcquireNextFrame(FRAME_TIMEOUT_MS, &mut frame_info, &mut resource)
        } {
            if error.code() == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok(());
            }
            return Err(format!("could not acquire a desktop frame: {error}").into());
        }
        let _frame = FrameGuard(self.duplication.clone());
        let shape = match frame_info.PointerShapeBufferSize {
            0 => None,
            size => Some(self.read_pointer_shape(size)?),
        };
        // Only the pointer changed when nothing was presented, and then the
        // frame's image is not the desktop. A new duplication's first frame
        // is such a frame, and its image is black: copy nothing until the
        // desktop is presented.
        let texture = if frame_info.LastPresentTime != 0 {
            let resource = resource.ok_or("Desktop Duplication returned no frame resource")?;
            let texture: ID3D11Texture2D = resource.cast()?;
            let mut texture_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { texture.GetDesc(&mut texture_desc) };
            if texture_desc.Width != u32::from(self.source_width)
                || texture_desc.Height != u32::from(self.source_height)
            {
                return Err("display mode changed".into());
            }
            if texture_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                return Err("desktop frames are not 32-bit BGRA".into());
            }
            self.collect_source_rects(&frame_info)?;
            (!self.source_rects.is_empty()).then_some(texture)
        } else {
            None
        };
        let staging = match &texture {
            Some(texture) => Some(self.copy_to_staging(texture)?),
            None => None,
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let _mapped = match &staging {
            Some(staging) => {
                unsafe {
                    self.context
                        .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                }
                Some(MappedTexture {
                    context: &self.context,
                    texture: staging,
                })
            }
            None => None,
        };
        let surface = match &_mapped {
            Some(_) => Some(mapped_surface(
                &mapped,
                self.source_width,
                self.source_height,
                self.rotation,
            )?),
            None => None,
        };

        let mut state = shared
            .state
            .lock()
            .map_err(|_| "capture state lock poisoned")?;
        let state = &mut *state;
        if frame_info.LastMouseUpdateTime != 0 {
            let position = frame_info.PointerPosition.Position;
            let visible = frame_info.PointerPosition.Visible.as_bool();
            if state
                .pointer
                .accept(self.owner, visible, frame_info.LastMouseUpdateTime)
            {
                // Positions are relative to this display.
                state.image.set_cursor_position(
                    self.origin.0 as i32 + position.x,
                    self.origin.1 as i32 + position.y,
                    visible,
                );
            }
        }
        if let Some(shape) = shape {
            state.image.set_cursor_shape(shape);
        }
        if let Some(surface) = &surface {
            for rect in &self.source_rects {
                let desktop = self.rotation.desktop_rect(
                    *rect,
                    i32::from(self.source_width),
                    i32::from(self.source_height),
                );
                if let Some(changed) = state.image.copy_from_at(surface, desktop, self.origin) {
                    state.captured.push(changed);
                }
            }
            if state.captured.len() > MAX_PENDING_RECTS {
                state.captured.clear();
                state.captured.push(state.image.bounds());
            }
            self.full_frame_pending = false;
        }
        // An idle desktop may not be presented for seconds, so a display is
        // live once it delivers any frame. Until it presents an image, the
        // picture a previous capture of this area served stays in place.
        if self.first_frame_pending {
            self.first_frame_pending = false;
            state.first_frames_pending -= 1;
        }
        state.changed = true;
        shared.changed.notify_all();
        Ok(())
    }

    /// Copy the changed regions of `texture` to the CPU-readable staging
    /// texture.
    fn copy_to_staging(
        &mut self,
        texture: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, Box<dyn Error>> {
        let staging = self.staging_texture()?;
        if self.source_rects.len() > MAX_REGION_COPIES {
            unsafe { self.context.CopyResource(&staging, texture) };
        } else {
            for rect in &self.source_rects {
                let region = D3D11_BOX {
                    left: rect.left as u32,
                    top: rect.top as u32,
                    front: 0,
                    right: rect.right as u32,
                    bottom: rect.bottom as u32,
                    back: 1,
                };
                unsafe {
                    self.context.CopySubresourceRegion(
                        &staging,
                        0,
                        region.left,
                        region.top,
                        0,
                        texture,
                        0,
                        Some(&region),
                    );
                }
            }
        }
        Ok(staging)
    }

    /// Collect changed regions of the captured image, clipped to its bounds.
    fn collect_source_rects(
        &mut self,
        frame_info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> Result<(), Box<dyn Error>> {
        let bounds = Rect::new(
            0,
            0,
            i32::from(self.source_width),
            i32::from(self.source_height),
        );
        self.source_rects.clear();
        if self.full_frame_pending || frame_info.TotalMetadataBufferSize == 0 {
            self.source_rects.push(bounds);
            return Ok(());
        }
        if frame_info.TotalMetadataBufferSize > MAX_FRAME_METADATA_BYTES {
            return Err("desktop frame metadata exceeds capture limits".into());
        }
        let capacity = frame_info.TotalMetadataBufferSize as usize;
        // Moved regions already hold their new pixels in the frame, so their
        // destinations are refreshed like dirty regions.
        let moves = read_metadata(
            &mut self.move_rects,
            capacity,
            |size, buffer, required| unsafe {
                self.duplication.GetFrameMoveRects(size, buffer, required)
            },
        )?;
        let dirty = read_metadata(
            &mut self.dirty_rects,
            capacity,
            |size, buffer, required| unsafe {
                self.duplication.GetFrameDirtyRects(size, buffer, required)
            },
        )?;
        let rects = self.move_rects[..moves]
            .iter()
            .map(|moved| moved.DestinationRect)
            .chain(self.dirty_rects[..dirty].iter().copied());
        for rect in rects {
            if let Some(rect) =
                Rect::new(rect.left, rect.top, rect.right, rect.bottom).intersect(bounds)
            {
                self.source_rects.push(rect);
            }
        }
        Ok(())
    }

    fn read_pointer_shape(&mut self, size: u32) -> Result<Option<CursorShape>, Box<dyn Error>> {
        if size > MAX_POINTER_SHAPE_BYTES {
            return Err("desktop pointer shape exceeds capture limits".into());
        }
        self.pointer_shape.resize(size as usize, 0);
        let mut required = 0;
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        unsafe {
            self.duplication.GetFramePointerShape(
                size,
                self.pointer_shape.as_mut_ptr().cast(),
                &mut required,
                &mut info,
            )?;
        }
        let kind = match info.Type as i32 {
            value if value == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 => {
                CursorKind::Monochrome
            }
            value if value == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 => CursorKind::Color,
            value if value == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 => {
                CursorKind::MaskedColor
            }
            _ => return Ok(None),
        };
        let data = self.pointer_shape[..(required.min(size)) as usize].to_vec();
        // An unusable shape hides the software cursor rather than stopping capture.
        Ok(CursorShape::new(kind, info.Width, info.Height, info.Pitch, data).ok())
    }

    fn staging_texture(&mut self) -> Result<ID3D11Texture2D, Box<dyn Error>> {
        let (width, height) = (u32::from(self.source_width), u32::from(self.source_height));
        if let Some((texture, staged_width, staged_height)) = &self.staging
            && (*staged_width, *staged_height) == (width, height)
        {
            return Ok(texture.clone());
        }
        let staging = staging_texture(&self.device, width, height)?;
        self.staging = Some((staging.clone(), width, height));
        Ok(staging)
    }
}

/// A texture that the CPU can read once captured pixels were copied into it.
fn staging_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, Box<dyn Error>> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging))? };
    Ok(staging.ok_or("Direct3D did not create a staging texture")?)
}

/// Read one kind of frame metadata into `buffer`, growing it when DXGI asks
/// for more space. Returns the number of entries.
fn read_metadata<T: Default + Clone>(
    buffer: &mut Vec<T>,
    capacity_bytes: usize,
    mut read: impl FnMut(u32, *mut T, &mut u32) -> windows::core::Result<()>,
) -> Result<usize, Box<dyn Error>> {
    let entry = size_of::<T>();
    buffer.resize(capacity_bytes.div_ceil(entry).max(1), T::default());
    for _ in 0..2 {
        let mut required = 0;
        let size = (buffer.len() * entry) as u32;
        match read(size, buffer.as_mut_ptr(), &mut required) {
            Ok(()) => return Ok((required as usize / entry).min(buffer.len())),
            Err(error) if error.code() == DXGI_ERROR_MORE_DATA => {
                if required > MAX_FRAME_METADATA_BYTES {
                    return Err("desktop frame metadata exceeds capture limits".into());
                }
                buffer.resize((required as usize).div_ceil(entry), T::default());
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err("desktop frame metadata kept growing".into())
}

/// The pixels of a mapped staging texture of `width` x `height` pixels.
fn mapped_surface(
    mapped: &D3D11_MAPPED_SUBRESOURCE,
    width: u16,
    height: u16,
    rotation: Rotation,
) -> Result<CaptureSurface<'_>, Box<dyn Error>> {
    let (width, height) = (usize::from(width), usize::from(height));
    let row_pitch = mapped.RowPitch as usize;
    if mapped.pData.is_null() || row_pitch < width * 4 || height == 0 {
        return Err("Desktop Duplication returned an invalid row layout".into());
    }
    // SAFETY: the mapped staging texture holds `height` rows of `row_pitch`
    // bytes, the last of which has at least `width` pixels, and stays mapped
    // while `mapped` is borrowed.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            mapped.pData.cast::<u8>(),
            row_pitch * (height - 1) + width * 4,
        )
    };
    Ok(CaptureSurface {
        bytes,
        row_pitch,
        width,
        height,
        rotation,
    })
}

fn device_name(name: &[u16]) -> String {
    let len = name
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(name.len());
    String::from_utf16_lossy(&name[..len])
}

/// The displays `--display` and the Server tab number, in DXGI enumeration
/// order, with their desktop areas in physical pixels. Empty when they
/// cannot be listed.
pub fn displays() -> Vec<DisplayArea> {
    // The UI thread keeps its own DPI awareness; areas are read in physical
    // pixels, as capture uses them.
    let previous =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let displays = attached_outputs()
        .map(|outputs| outputs.into_iter().map(|output| output.area).collect())
        .unwrap_or_default();
    if !previous.is_null() {
        unsafe { SetThreadDpiAwarenessContext(previous as DPI_AWARENESS_CONTEXT) };
    }
    displays
}

/// Display outputs in the current desktop layout, in DXGI enumeration order.
fn attached_outputs() -> Result<Vec<AttachedOutput>, Box<dyn Error>> {
    attached_outputs_in(&monitor_layout())
}

fn attached_outputs_in(layout: &[DisplayArea]) -> Result<Vec<AttachedOutput>, Box<dyn Error>> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut outputs = Vec::new();
    'adapters: for adapter_index in 0..16 {
        let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => return Err(error.into()),
        };
        for output_index in 0..16 {
            let output = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(output) => output,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(error.into()),
            };
            let desc: DXGI_OUTPUT_DESC = unsafe { output.GetDesc()? };
            let name = device_name(&desc.DeviceName);
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let rect = desc.DesktopCoordinates;
            let Some(area) = current_output_area(
                &name,
                Rect::new(rect.left, rect.top, rect.right, rect.bottom),
                layout,
            ) else {
                continue;
            };
            outputs.push(AttachedOutput {
                adapter: adapter.clone(),
                output,
                area: area.clone(),
                rotation: desc.Rotation,
            });
            if outputs.len() == MAX_DISPLAYS {
                break 'adapters;
            }
        }
    }
    Ok(outputs)
}

/// GDI can already have the new main display while DXGI still lists the
/// removed output at the origin. Wait for matching geometry, and use GDI's
/// primary flag rather than inferring it from stale DXGI coordinates.
fn current_output_area<'a>(
    name: &str,
    rect: Rect,
    layout: &'a [DisplayArea],
) -> Option<&'a DisplayArea> {
    layout
        .iter()
        .find(|area| area.name.eq_ignore_ascii_case(name) && area.rect == rect)
}

/// GDI device names, in upper case, of the desktop displays at least one
/// connected monitor shows, or `None` when Windows cannot say. Windows can
/// keep an unplugged monitor's display on the desktop, marked unavailable,
/// for a while or for good; Desktop Duplication of it then waits for frames
/// that never come, without an error.
fn connected_sources() -> Option<HashSet<String>> {
    // The topology can change between sizing and reading; try again, and
    // give up (keeping every display) if it keeps changing.
    let mut active = None;
    for _ in 0..4 {
        let (mut path_count, mut mode_count) = (0u32, 0u32);
        if unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        } != ERROR_SUCCESS
        {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        match unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        } {
            ERROR_SUCCESS => {
                paths.truncate(path_count as usize);
                active = Some(paths);
                break;
            }
            ERROR_INSUFFICIENT_BUFFER => {}
            _ => return None,
        }
    }
    let paths = active?;
    let mut connected = HashSet::new();
    for path in paths
        .iter()
        .filter(|path| path.targetInfo.targetAvailable != 0)
    {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        source.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        source.header.adapterId = path.sourceInfo.adapterId;
        source.header.id = path.sourceInfo.id;
        if unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } != ERROR_SUCCESS as i32 {
            return None;
        }
        connected.insert(device_name(&source.viewGdiDeviceName).to_ascii_uppercase());
    }
    Some(connected)
}

/// The monitors on the desktop as GDI reports them, without displays no
/// connected monitor shows. Cheap enough to compare twice a second, unlike
/// enumerating DXGI outputs.
fn monitor_layout() -> Vec<DisplayArea> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        // SAFETY: `data` is the vector passed to EnumDisplayMonitors below,
        // which calls back synchronously.
        let monitors = unsafe { &mut *(data.0 as *mut Vec<DisplayArea>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if unsafe {
            GetMonitorInfoW(
                monitor,
                (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>(),
            )
        }
        .as_bool()
        {
            let area = info.monitorInfo.rcMonitor;
            monitors.push(DisplayArea {
                name: device_name(&info.szDevice),
                rect: Rect::new(area.left, area.top, area.right, area.bottom),
                primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
            });
        }
        BOOL::from(monitors.len() < MAX_MONITORS)
    }
    let mut monitors = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut monitors as *mut Vec<DisplayArea> as isize),
        );
    }
    connected_displays(monitors, connected_sources().as_ref())
}

fn rotation(rotation: DXGI_MODE_ROTATION) -> Result<Rotation, &'static str> {
    match rotation {
        DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED => Ok(Rotation::Identity),
        DXGI_MODE_ROTATION_ROTATE90 => Ok(Rotation::Rotate90),
        DXGI_MODE_ROTATION_ROTATE180 => Ok(Rotation::Rotate180),
        DXGI_MODE_ROTATION_ROTATE270 => Ok(Rotation::Rotate270),
        _ => Err("unsupported display rotation"),
    }
}

struct MappedTexture<'a> {
    context: &'a ID3D11DeviceContext,
    texture: &'a ID3D11Texture2D,
}

impl Drop for MappedTexture<'_> {
    fn drop(&mut self) {
        unsafe { self.context.Unmap(self.texture, 0) };
    }
}

/// Releases an acquired frame; holds its own reference to the duplication.
struct FrameGuard(IDXGIOutputDuplication);

impl Drop for FrameGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.ReleaseFrame();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_host::choose_displays;
    use topvnc::ServedDisplays;

    fn recovery_displays() -> Vec<DisplayArea> {
        vec![
            DisplayArea {
                name: "\\\\.\\DISPLAY5".into(),
                rect: Rect::new(-5120, 0, 0, 1440),
                primary: false,
            },
            DisplayArea {
                name: "\\\\.\\DISPLAY1".into(),
                rect: Rect::new(0, 0, 2560, 1600),
                primary: true,
            },
        ]
    }

    #[test]
    fn partial_dxgi_snapshots_serve_the_main_without_renumbering_the_selection() {
        let mut layout = recovery_displays();
        layout.push(DisplayArea {
            name: "\\\\.\\DISPLAY3".into(),
            rect: Rect::new(2560, 0, 4480, 1080),
            primary: false,
        });
        // The primary is already current, but another output has not caught
        // up. Accepting this list would move DISPLAY3 into display 2's slot.
        let partial = [layout[1].clone(), layout[2].clone()];
        for selection in [
            DisplaySelection::Primary,
            DisplaySelection::Number(2),
            DisplaySelection::All,
        ] {
            let plan = DisplayPlan::for_layout(selection, &partial, &layout).unwrap();
            assert!(plan.incomplete);
            assert_eq!(plan.outputs, [(layout[1].name.clone(), layout[1].rect)]);
        }
        assert!(
            !DisplayPlan::for_layout(DisplaySelection::All, &layout, &layout)
                .unwrap()
                .incomplete
        );
        assert!(DisplayPlan::for_layout(DisplaySelection::Primary, &[], &[]).is_err());
        assert!(DisplayPlan::for_layout(DisplaySelection::Primary, &layout[2..], &layout).is_err());
        let mut stale = layout.clone();
        stale[0].rect = Rect::new(0, 0, 5120, 1440);
        assert!(
            DisplayPlan::for_layout(DisplaySelection::All, &stale, &layout)
                .unwrap()
                .incomplete
        );
    }

    #[test]
    fn startup_requires_a_first_frame_from_every_selected_output() {
        let shared = CaptureShared::new(4, 2, 2);
        assert!(shared.wait_for_first_frames(Duration::ZERO).is_err());
        {
            let mut state = shared.state.lock().unwrap();
            // Frames from only one output cannot make a combined capture
            // live, whatever they changed.
            state.changed = true;
            state.first_frames_pending = 1;
        }
        assert!(shared.wait_for_first_frames(Duration::ZERO).is_err());
        shared.state.lock().unwrap().first_frames_pending = 0;
        shared.wait_for_first_frames(Duration::ZERO).unwrap();
        // Waiting for readiness must leave the first image pending for the
        // serving loop, including black gaps between monitors.
        let state = shared.state.lock().unwrap();
        assert!(state.changed);
        assert_eq!(state.captured, [Rect::new(0, 0, 4, 2)]);
    }

    /// A capture of `area` without threads; the test delivers its frames.
    fn headless_capture(area: Rect, previous: Option<&CapturePicture>) -> DesktopCapture {
        let width = (area.right - area.left) as u16;
        let height = (area.bottom - area.top) as u16;
        let capture = DesktopCapture {
            backend: CaptureBackend::Duplication,
            uses_graphics_capture: false,
            shared: Arc::new(CaptureShared::new(width, height, 1)),
            stop: Arc::new(AtomicBool::new(false)),
            threads: Vec::new(),
            placement: DisplayPlacement {
                left: area.left,
                top: area.top,
                width,
                height,
                served_width: width,
                served_height: height,
            },
        };
        capture.continue_from(previous);
        capture
    }

    /// Deliver a frame as a capture thread does: with the desktop image, or
    /// pointer-only, as Windows reports a new duplication's first frame.
    fn deliver(capture: &DesktopCapture, image: Option<&CaptureSurface<'_>>) {
        let mut state = capture.shared.state.lock().unwrap();
        let state = &mut *state;
        if let Some(image) = image {
            let bounds = state.image.bounds();
            if let Some(changed) = state.image.copy_from_at(image, bounds, (0, 0)) {
                state.captured.push(changed);
            }
        }
        state.changed = true;
    }

    #[test]
    fn a_restarted_capture_serves_the_last_picture_until_its_display_presents() {
        let area = Rect::new(0, 0, 4, 2);
        // BGRA bytes of a desktop that is 0x112233 everywhere.
        let bytes = [0x33, 0x22, 0x11, 0xff].repeat(8);
        let desktop = CaptureSurface {
            bytes: &bytes,
            row_pitch: 16,
            width: 4,
            height: 2,
            rotation: Rotation::Identity,
        };
        let first = headless_capture(area, None);
        deliver(&first, Some(&desktop));
        let mut served = vec![0; 8];
        first.next_frame(&mut served, &mut Vec::new()).unwrap();
        assert_eq!(served, [0x11_2233; 8]);

        // The restart's first frame only moves the pointer. Viewers keep
        // their picture and are sent nothing.
        let picture = first.into_picture().unwrap();
        let restarted = headless_capture(area, Some(&picture));
        deliver(&restarted, None);
        let mut damage = Vec::new();
        restarted.next_frame(&mut served, &mut damage).unwrap();
        assert_eq!(served, [0x11_2233; 8]);
        assert!(damage.is_empty());
        // The presented desktop replaces it.
        deliver(&restarted, Some(&desktop));
        restarted.next_frame(&mut served, &mut damage).unwrap();
        assert_eq!(damage, [area]);
        assert_eq!(served, [0x11_2233; 8]);

        // Regions captured but not yet presented when capture stopped are
        // still sent.
        let changed = Rect::new(1, 0, 2, 1);
        restarted
            .shared
            .state
            .lock()
            .unwrap()
            .captured
            .push(changed);
        let picture = restarted.into_picture().unwrap();
        let resumed = headless_capture(area, Some(&picture));
        damage.clear();
        resumed.next_frame(&mut served, &mut damage).unwrap();
        assert_eq!(damage, [changed]);

        // Without that picture, the same pointer-only frame serves black,
        // as a capture of another area does.
        for other in [area, Rect::new(4, 0, 8, 2)] {
            let fresh = headless_capture(other, (other != area).then_some(&picture));
            deliver(&fresh, None);
            let mut served = vec![0x11_2233; 8];
            fresh.next_frame(&mut served, &mut Vec::new()).unwrap();
            assert_eq!(served, [0; 8], "{other:?}");
        }
    }

    #[test]
    fn first_frame_failure_and_timeout_follow_the_same_primary_fallback() {
        let attached = recovery_displays();
        for selection in [DisplaySelection::Number(1), DisplaySelection::All] {
            for fails in [true, false] {
                let mut attempts = 0;
                let (shared, plan) = capture_selected_or_primary(
                    DisplayPlan::new(selection, &attached).unwrap(),
                    &attached,
                    |plan| {
                        attempts += 1;
                        let shared = CaptureShared::new(4, 2, plan.outputs.len());
                        {
                            let mut state = shared.state.lock().unwrap();
                            if plan.chosen.indices == [1] {
                                state.first_frames_pending = 0;
                            } else if fails {
                                state.error =
                                    Some("first acquisition lost the selected output".into());
                            }
                        }
                        Ok(shared)
                    },
                    |shared| shared.wait_for_first_frames(Duration::ZERO),
                )
                .unwrap();
                assert_eq!(attempts, 2);
                assert_eq!(plan.outputs[0].0, attached[1].name);
                assert_eq!(plan.chosen.bounds, attached[1].rect);
                assert!(plan.fallback_notice().is_some());
                shared.wait_for_first_frames(Duration::ZERO).unwrap();
            }
        }
    }

    #[test]
    fn first_frame_wait_observes_worker_errors_even_after_all_images_arrive() {
        let shared = CaptureShared::new(4, 2, 1);
        thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                shared
                    .wait_for_first_frames(FIRST_FRAME_TIMEOUT)
                    .map_err(|error| error.to_string())
            });
            {
                let mut state = shared.state.lock().unwrap();
                state.first_frames_pending = 0;
                state.error = Some("capture stopped after its first image".into());
            }
            shared.changed.notify_all();
            assert_eq!(
                waiter.join().unwrap().unwrap_err(),
                "capture stopped after its first image"
            );
        });
    }

    #[test]
    fn failed_first_acquisition_releases_capture_before_trying_the_primary() {
        struct CaptureLease<'a> {
            active: &'a AtomicU32,
            primary: bool,
        }
        impl Drop for CaptureLease<'_> {
            fn drop(&mut self) {
                self.active.fetch_sub(1, Ordering::SeqCst);
            }
        }

        let active = AtomicU32::new(0);
        let (capture, plan) = capture_selected_or_primary(
            DisplayPlan::new(DisplaySelection::Number(1), &recovery_displays()).unwrap(),
            &recovery_displays(),
            |plan| {
                assert_eq!(active.fetch_add(1, Ordering::SeqCst), 0);
                Ok(CaptureLease {
                    active: &active,
                    primary: plan.chosen.indices == [1],
                })
            },
            |capture| {
                if capture.primary {
                    Ok(())
                } else {
                    Err("first acquisition failed".into())
                }
            },
        )
        .unwrap();
        assert_eq!(plan.chosen.indices, [1]);
        assert_eq!(active.load(Ordering::SeqCst), 1);
        drop(capture);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn stale_dxgi_outputs_cannot_replace_the_current_main_display() {
        let layout = vec![recovery_displays()[1].clone()];
        // The disconnected external output still has the old main area in
        // DXGI, including when it has the same size as the replacement.
        assert!(current_output_area("\\\\.\\DISPLAY5", layout[0].rect, &layout).is_none());
        // A surviving output's stale position is not used for input mapping.
        assert!(
            current_output_area("\\\\.\\DISPLAY1", Rect::new(5120, 0, 7680, 1600), &layout)
                .is_none()
        );
        let main = current_output_area("\\\\.\\display1", layout[0].rect, &layout).unwrap();
        assert_eq!(main, &layout[0]);
        assert!(main.primary);
        assert!(current_output_area(&main.name, main.rect, &[]).is_none());
        // Mirroring can put a non-primary output at the origin too.
        let mut mirrored = recovery_displays();
        mirrored[0].rect = mirrored[1].rect;
        assert!(
            !current_output_area(&mirrored[0].name, mirrored[0].rect, &mirrored)
                .unwrap()
                .primary
        );
    }

    #[test]
    fn failed_selected_capture_serves_the_current_primary_and_retains_the_selection() {
        let attached = recovery_displays();
        let mut follower = DisplayFollower::new(DisplaySelection::Number(1));
        let mut attempted = Vec::new();
        let (bounds, plan) = capture_selected_or_primary(
            DisplayPlan::new(follower.selection(), &attached).unwrap(),
            &attached,
            |plan| {
                attempted.push(plan.outputs.clone());
                if plan.chosen.indices == [0] {
                    Err("external output disconnected".into())
                } else {
                    Ok(plan.chosen.bounds)
                }
            },
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(attempted.len(), 2);
        assert_eq!(attempted[0][0].0, attached[0].name);
        assert_eq!(attempted[1][0].0, attached[1].name);
        assert_eq!(bounds, attached[1].rect);
        assert_eq!(
            plan.announcement(),
            ServedDisplays {
                served: 2,
                count: 2
            }
        );
        assert!(
            plan.fallback_notice()
                .unwrap()
                .contains("external output disconnected")
        );
        follower.started(plan, attached.clone());
        assert_eq!(follower.selection(), DisplaySelection::Number(1));
        for _ in 0..3 {
            assert_eq!(
                follower.layout_read(attached.clone(), || Ok(attached.clone())),
                DisplayChange::None
            );
        }
        // A later topology change retries the requested output.
        let mut returned = attached.clone();
        returned[0].rect = Rect::new(2560, 0, 7680, 1440);
        assert_eq!(
            follower.layout_read(returned.clone(), || Ok(returned.clone())),
            DisplayChange::None
        );
        assert_eq!(
            follower.layout_read(returned.clone(), || Ok(returned.clone())),
            DisplayChange::Restart
        );
        follower.stopped();
        let (_, restored) = capture_selected_or_primary(
            DisplayPlan::new(follower.selection(), &returned).unwrap(),
            &returned,
            |plan| Ok(plan.chosen.bounds),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(restored.outputs[0].0, attached[0].name);
        assert_eq!(restored.fallback_notice(), None);
    }

    #[test]
    fn all_display_capture_can_fall_back_to_the_primary() {
        let attached = recovery_displays();
        let mut attempted = Vec::new();
        let (_, plan) = capture_selected_or_primary(
            DisplayPlan::new(DisplaySelection::All, &attached).unwrap(),
            &attached,
            |plan| {
                attempted.push(plan.chosen.indices.clone());
                if plan.outputs.len() > 1 {
                    Err("one output cannot be duplicated".into())
                } else {
                    Ok(())
                }
            },
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(attempted, [vec![0, 1], vec![1]]);
        assert_eq!(plan.chosen.bounds, attached[1].rect);
        assert!(plan.fallback_notice().is_some());
    }

    #[test]
    fn capture_fallback_never_retries_the_same_output_or_an_inaccessible_desktop() {
        let attached = recovery_displays();
        for selection in [
            DisplaySelection::Primary,
            DisplaySelection::Number(2),
            DisplaySelection::Number(9),
        ] {
            let mut attempts = 0;
            let error = capture_selected_or_primary::<()>(
                DisplayPlan::new(selection, &attached).unwrap(),
                &attached,
                |_| {
                    attempts += 1;
                    Err("main output unavailable".into())
                },
                |_| panic!("failed creation cannot be checked for readiness"),
            )
            .unwrap_err();
            assert_eq!(attempts, 1);
            assert_eq!(error.to_string(), "main output unavailable");
        }
        let mut attempts = 0;
        let error = capture_selected_or_primary::<()>(
            DisplayPlan::new(DisplaySelection::Number(1), &attached).unwrap(),
            &attached,
            |_| {
                attempts += 1;
                Err(Box::new(CaptureUnavailable {
                    status: CaptureStatus::SecureDesktop,
                    message: "desktop access denied".into(),
                }))
            },
            |_| panic!("an inaccessible desktop cannot be checked for readiness"),
        )
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert_eq!(
            capture_failure_status(error.as_ref()),
            CaptureStatus::SecureDesktop
        );
    }

    #[test]
    fn failed_primary_fallback_preserves_both_errors_and_the_capture_status() {
        let mut attempts = 0;
        let error = capture_selected_or_primary::<()>(
            DisplayPlan::new(DisplaySelection::Number(1), &recovery_displays()).unwrap(),
            &recovery_displays(),
            |_| {
                attempts += 1;
                if attempts == 1 {
                    Err("selected output disappeared".into())
                } else {
                    Err(Box::new(CaptureUnavailable {
                        status: CaptureStatus::SecureDesktop,
                        message: "desktop switched during recovery".into(),
                    }))
                }
            },
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(attempts, 2);
        assert!(error.to_string().contains("selected output disappeared"));
        assert!(
            error
                .to_string()
                .contains("desktop switched during recovery")
        );
        assert_eq!(
            capture_failure_status(error.as_ref()),
            CaptureStatus::SecureDesktop
        );
    }

    #[test]
    fn a_successful_capture_does_not_try_another_display() {
        let mut attempts = 0;
        let (_, plan) = capture_selected_or_primary(
            DisplayPlan::new(DisplaySelection::Number(1), &recovery_displays()).unwrap(),
            &recovery_displays(),
            |_| {
                attempts += 1;
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(attempts, 1);
        assert_eq!(plan.chosen.indices, [0]);
        assert_eq!(plan.fallback_notice(), None);
        assert!(DisplayPlan::new(DisplaySelection::Primary, &[]).is_err());
    }

    #[test]
    fn input_injection_checks_partial_and_silent_windows_rejections() {
        assert!(!input_injection_result(0, 0, 0).unwrap());
        assert!(input_injection_result(2, 2, 0).unwrap());
        assert!(input_injection_result(2, 0, 0).is_err());
        assert!(input_injection_result(2, 1, 0).is_err());
        assert!(
            input_injection_result(2, 0, 5)
                .unwrap_err()
                .to_string()
                .contains("Windows error 5")
        );
    }

    fn app(name: &str, elevated: bool) -> ForegroundApp {
        ForegroundApp {
            name: Some(name.into()),
            elevated,
        }
    }

    #[test]
    fn an_elevated_app_in_front_is_told_apart_from_other_rejections() {
        const MEDIUM: u32 = 0x2000;
        const HIGH: u32 = 0x3000;
        const SYSTEM: u32 = 0x4000;
        assert!(runs_above(Ok(MEDIUM), Ok(HIGH)));
        assert!(!runs_above(Ok(HIGH), Ok(HIGH)));
        assert!(!runs_above(Ok(SYSTEM), Ok(HIGH)));
        assert!(!runs_above(Ok(HIGH), Ok(MEDIUM)));
        // A token this process may not read belongs to a more privileged one.
        assert!(runs_above(Ok(MEDIUM), Err(ERROR_ACCESS_DENIED)));
        assert!(!runs_above(Ok(MEDIUM), Err(6)));
        assert!(!runs_above(Err(5), Ok(HIGH)));

        let task_manager = app("Taskmgr.exe", true);
        assert_eq!(
            rejection_status(Some(&task_manager)),
            InputStatus::BlockedByElevatedApp
        );
        assert_eq!(
            rejection_status(Some(&app("notepad.exe", false))),
            InputStatus::Rejected
        );
        // No window in front, as on the secure desktop.
        assert_eq!(rejection_status(None), InputStatus::Rejected);

        let error = std::io::Error::other("SendInput accepted 0/1 events");
        let message = rejection_message(&error, Some(&task_manager));
        assert!(message.contains("Taskmgr.exe"), "{message}");
        assert!(message.contains("TopVNC Host service"), "{message}");
        assert!(message.contains("SendInput accepted 0/1"), "{message}");
        let unnamed = ForegroundApp {
            name: None,
            elevated: true,
        };
        assert!(rejection_message(&error, Some(&unnamed)).starts_with(
            "Windows rejected remote input: An app with more privileges than this server is in front"
        ));
        assert!(rejection_message(&error, None).contains("desktop is locked"));
    }

    #[test]
    fn this_process_reads_its_own_integrity_level() {
        let own = integrity_level(unsafe { GetCurrentProcess() });
        assert!(own.is_ok_and(|level| level >= 0x1000), "{own:?}");
        assert!(!runs_above(own, own));
    }

    #[test]
    fn viewers_and_the_host_learn_each_rejection_cause_once_and_when_input_resumes() {
        let task_manager = app("Taskmgr.exe", true);
        let mut rejection = InputRejection::default();
        assert!(!rejection.rejected());
        // Accepted input announces nothing new.
        assert_eq!(rejection.succeeded(), (None, false));

        assert_eq!(
            rejection.failed(Some(&task_manager)),
            (Some(InputStatus::BlockedByElevatedApp), true)
        );
        assert!(rejection.rejected() && rejection.blocked_by_elevated_app());
        // Repeated rejections, such as on mouse motion, are not news.
        assert_eq!(rejection.failed(Some(&task_manager)), (None, false));
        // Another elevated app is news to the host, not to viewers.
        assert_eq!(
            rejection.failed(Some(&app("regedit.exe", true))),
            (None, true)
        );
        // Still elevated: nothing changes while idle.
        assert_eq!(rejection.foreground_changed(Some(&task_manager)), None);
        // The elevated app left the front: viewers are told before input is
        // tried, the host only once input actually succeeds.
        assert_eq!(
            rejection.foreground_changed(Some(&app("explorer.exe", false))),
            Some(InputStatus::Accepted)
        );
        assert!(rejection.rejected() && !rejection.blocked_by_elevated_app());
        // A rejection now must be checked at once, as viewers think input
        // works.
        assert!(rejection.announced_accepted());
        assert_eq!(rejection.foreground_changed(None), None);
        assert_eq!(rejection.succeeded(), (None, true));
        assert!(!rejection.rejected());

        // Rejected with no elevated app in front, as on the lock screen.
        assert_eq!(rejection.failed(None), (Some(InputStatus::Rejected), true));
        // That cause is not cleared by the foreground check.
        assert_eq!(rejection.foreground_changed(None), None);
        assert_eq!(
            rejection.failed(Some(&task_manager)),
            (Some(InputStatus::BlockedByElevatedApp), true)
        );
        assert_eq!(rejection.succeeded(), (Some(InputStatus::Accepted), true));
    }

    #[test]
    fn console_interrupt_requests_graceful_server_shutdown() {
        SERVER_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
        assert_eq!(unsafe { console_control_handler(u32::MAX) }, 0);
        assert_eq!(unsafe { console_control_handler(CTRL_C_EVENT) }, 1);
        assert!(SERVER_SHUTDOWN_REQUESTED.load(Ordering::Acquire));
        SERVER_SHUTDOWN_REQUESTED.store(false, Ordering::Release);
    }

    #[test]
    fn dxgi_rotations_map_to_capture_rotations() {
        assert_eq!(
            rotation(DXGI_MODE_ROTATION_UNSPECIFIED),
            Ok(Rotation::Identity)
        );
        assert_eq!(
            rotation(DXGI_MODE_ROTATION_ROTATE90),
            Ok(Rotation::Rotate90)
        );
        assert_eq!(
            rotation(DXGI_MODE_ROTATION_ROTATE270),
            Ok(Rotation::Rotate270)
        );
        assert!(rotation(DXGI_MODE_ROTATION(99)).is_err());
    }

    #[test]
    fn button_transitions_press_and_release_only_changed_buttons() {
        let flags = |inputs: Vec<INPUT>| {
            inputs
                .iter()
                .map(|input| unsafe { input.Anonymous.mi.dwFlags })
                .collect::<Vec<_>>()
        };
        assert_eq!(flags(button_inputs(0, 0)), Vec::<u32>::new());
        assert_eq!(
            flags(button_inputs(BUTTON_LEFT, BUTTON_RIGHT)),
            [MOUSEEVENTF_LEFTUP, MOUSEEVENTF_RIGHTDOWN]
        );
        assert_eq!(
            flags(button_inputs(BUTTON_MIDDLE, BUTTON_MIDDLE)),
            Vec::<u32>::new()
        );
        let inputs = button_inputs(BUTTON_FORWARD, BUTTON_BACK);
        assert_eq!(flags(inputs.clone()), [MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP]);
        let data = inputs
            .iter()
            .map(|input| unsafe { input.Anonymous.mi.mouseData })
            .collect::<Vec<_>>();
        assert_eq!(data, [u32::from(XBUTTON1), u32::from(XBUTTON2)]);
    }

    #[test]
    fn metadata_reads_grow_the_buffer_when_dxgi_needs_more_space() {
        let mut buffer = Vec::<RECT>::new();
        let mut calls = 0;
        let count = read_metadata(&mut buffer, 16, |size, pointer, required| {
            calls += 1;
            let needed = 3 * size_of::<RECT>() as u32;
            *required = needed;
            if size < needed {
                return Err(DXGI_ERROR_MORE_DATA.into());
            }
            unsafe {
                *pointer.add(2) = RECT {
                    left: 1,
                    top: 2,
                    right: 3,
                    bottom: 4,
                }
            };
            Ok(())
        })
        .unwrap();
        assert_eq!((count, calls), (3, 2));
        assert_eq!(buffer[2].right, 3);
    }

    fn sorted(mut displays: Vec<DisplayArea>) -> Vec<DisplayArea> {
        displays.sort_by(|a, b| a.name.cmp(&b.name));
        displays
    }

    fn size(rect: Rect) -> (u16, u16) {
        (
            (rect.right - rect.left) as u16,
            (rect.bottom - rect.top) as u16,
        )
    }

    /// The cheap GDI layout must describe the same displays as DXGI, or
    /// layout changes would be misread.
    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn gdi_and_dxgi_agree_on_attached_displays() {
        enable_thread_dpi_awareness();
        let displays = displays();
        assert!(!displays.is_empty());
        assert_eq!(displays.iter().filter(|display| display.primary).count(), 1);
        assert_eq!(sorted(monitor_layout()), sorted(displays));
    }

    /// Every display a monitor shows is reported connected, so filtering by
    /// connection leaves a normally attached desktop unchanged.
    #[test]
    #[ignore = "requires an interactive Windows desktop"]
    fn every_attached_display_has_a_connected_monitor() {
        enable_thread_dpi_awareness();
        let connected = connected_sources().expect("Windows reports display paths");
        assert!(!connected.is_empty());
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.unwrap();
        let mut attached = Vec::new();
        for adapter_index in 0.. {
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(adapter_index) }) else {
                break;
            };
            for output_index in 0.. {
                let Ok(output) = (unsafe { adapter.EnumOutputs(output_index) }) else {
                    break;
                };
                let desc = unsafe { output.GetDesc() }.unwrap();
                if desc.AttachedToDesktop.as_bool() {
                    attached.push(device_name(&desc.DeviceName).to_ascii_uppercase());
                }
            }
        }
        assert!(!attached.is_empty());
        for name in &attached {
            assert!(connected.contains(name), "{name} is not in {connected:?}");
        }
    }

    /// Restarts capture as a capture error or layout change does, at once
    /// and after the retry delay, and checks that viewers never get a black
    /// picture in between. A new duplication's first frame is pointer-only;
    /// its image is black when no duplication ran for a while. Windows may
    /// not present an idle desktop for seconds.
    #[test]
    #[ignore = "captures the live Windows desktop; run with --test-threads=1"]
    fn restarted_captures_never_serve_a_black_desktop() {
        enable_thread_dpi_awareness();
        let mut follower = DisplayFollower::new(DisplaySelection::Primary);
        let (mut capture, _) =
            start_capture(&mut follower, None, CaptureBackend::Duplication).unwrap();
        let size = usize::from(capture.placement.width) * usize::from(capture.placement.height);
        let mut served = vec![0; size];
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(500)
            || served.iter().all(|pixel| *pixel == 0)
        {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the desktop was never presented"
            );
            capture.next_frame(&mut served, &mut Vec::new()).unwrap();
        }
        for restart in 0..20 {
            let before = served.clone();
            let picture = capture.into_picture();
            follower.stopped();
            if restart % 2 == 1 {
                thread::sleep(CAPTURE_RETRY_MIN);
            }
            (capture, _) =
                start_capture(&mut follower, picture.as_ref(), CaptureBackend::Duplication)
                    .unwrap();
            // Present at once and for a while, as the serving loop does.
            let started = Instant::now();
            while started.elapsed() < Duration::from_millis(300) {
                capture.next_frame(&mut served, &mut Vec::new()).unwrap();
                let blackened = before
                    .iter()
                    .zip(&served)
                    .filter(|&(before, now)| *before != 0 && *now == 0)
                    .count();
                // A black flash blanks nearly every pixel; ordinary desktop
                // changes, such as scrolling text, blank far fewer.
                assert!(
                    blackened < size / 2,
                    "restart {restart}: {blackened} of {size} pixels turned black"
                );
            }
        }
    }

    /// Captures every display alone and all together, and checks that each
    /// display's area of the combined image received pixels.
    #[test]
    #[ignore = "captures the live Windows desktop; run with --test-threads=1"]
    fn captures_each_and_all_live_displays() {
        enable_thread_dpi_awareness();
        let displays = displays();
        let mut selections = vec![DisplaySelection::Primary, DisplaySelection::All];
        selections.extend((1..=displays.len()).map(DisplaySelection::Number));
        for selection in selections {
            let (capture, plan) = start_capture(
                &mut DisplayFollower::new(selection),
                None,
                CaptureBackend::Duplication,
            )
            .unwrap();
            let chosen = choose_displays(selection, &displays).unwrap();
            assert_eq!(plan.chosen, chosen);
            assert_eq!(
                (capture.placement.width, capture.placement.height),
                size(chosen.bounds),
                "{selection}"
            );
            let mut pixels = vec![
                0;
                usize::from(capture.placement.width)
                    * usize::from(capture.placement.height)
            ];
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(2) {
                capture.next_frame(&mut pixels, &mut Vec::new()).unwrap();
            }
            let stride = usize::from(capture.placement.width);
            for &index in &chosen.indices {
                let area = displays[index]
                    .rect
                    .offset(-chosen.bounds.left, -chosen.bounds.top);
                let colors = (area.top as usize..area.bottom as usize)
                    .step_by(7)
                    .flat_map(|y| {
                        let row = &pixels[y * stride..][..stride];
                        row[area.left as usize..area.right as usize]
                            .iter()
                            .step_by(7)
                            .copied()
                    })
                    .collect::<std::collections::HashSet<_>>();
                // A desktop with a taskbar or wallpaper has many colors; an
                // area never copied stays black.
                assert!(
                    colors.len() > 1,
                    "{selection}: {} received no pixels",
                    displays[index].name
                );
            }
        }
        // With the real attached displays, naming the captured display
        // differently keeps the capture; another display needs a new one.
        let primary = displays.iter().position(|display| display.primary).unwrap();
        let mut follower = DisplayFollower::new(DisplaySelection::Primary);
        let (_capture, _) =
            start_capture(&mut follower, None, CaptureBackend::Duplication).unwrap();
        assert_eq!(
            follower.request(primary as u8 + 1, attached_areas),
            DisplayChange::None
        );
        assert_eq!(
            follower.plan().unwrap().announcement().served,
            primary as u8 + 1
        );
        if displays.len() > 1 {
            let other = (primary + 1) % displays.len();
            assert_eq!(
                follower.request(other as u8 + 1, attached_areas),
                DisplayChange::Restart
            );
        }
        // An unchanged layout never restarts capture.
        for _ in 0..3 {
            assert_eq!(
                follower.layout_read(monitor_layout(), attached_areas),
                DisplayChange::None
            );
        }
    }

    /// Proof on real hardware, with a person: serves the primary display on
    /// loopback while you change the main display (Settings > System >
    /// Display > Make this my main display) or unplug or plug in a monitor,
    /// then checks that the viewer ends on what is now the primary display.
    /// Waits up to `TOPVNC_MANUAL_SECONDS` (default 120) for the change:
    ///
    /// cargo test --bin topvnc -- --ignored follows_display_changes_made_by_hand --nocapture
    #[test]
    #[ignore = "needs someone to change the main display or unplug a monitor while it runs"]
    fn follows_display_changes_made_by_hand() {
        enable_thread_dpi_awareness();
        let seconds = std::env::var("TOPVNC_MANUAL_SECONDS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(120);
        // What the viewer must show for a layout: the primary display, its
        // number, and the attached count.
        let expected = |displays: &[DisplayArea]| {
            let primary = displays.iter().position(|display| display.primary)?;
            Some((
                size(displays[primary].rect),
                ServedDisplays {
                    served: primary as u8 + 1,
                    count: displays.len() as u8,
                },
            ))
        };
        let initial = displays();
        let shutdown = AtomicBool::new(false);
        let (notices, receiver) = std::sync::mpsc::channel();
        let notices = Mutex::new(notices);
        let report = |notice: ServerNotice| {
            let _ = notices.lock().unwrap().send(notice);
        };
        let options = ServeOptions {
            tls: topvnc::transport::TlsOptions {
                unencrypted: true,
                ..Default::default()
            },
            address: "127.0.0.1:0".into(),
            allow_insecure: true,
            ..parse_serve_arguments(&[]).unwrap()
        };
        thread::scope(|scope| {
            let host = scope.spawn(|| {
                serve(options, None, &shutdown, &report).map_err(|error| error.to_string())
            });
            let address = loop {
                match receiver.recv_timeout(Duration::from_secs(10)).unwrap() {
                    ServerNotice::Serving { address, .. } => break address,
                    _ => continue,
                }
            };
            let mut session = topvnc::Session::connect_with_encoding(
                &address.to_string(),
                true,
                topvnc::Encoding::Tight { quality: 6 },
                || unreachable!(),
            )
            .unwrap();
            let writer = session.writer();
            // The viewer reads on its own thread, so a quiet desktop that
            // sends nothing cannot stall the checks below.
            let (views, seen) = std::sync::mpsc::channel();
            let viewer = scope.spawn(move || {
                let (width, height) = (session.info.width, session.info.height);
                let mut framebuffer = Framebuffer::new(width, height).unwrap();
                let writer = session.writer();
                let _ = writer.request_update(false, width, height);
                while session
                    .read_update_pipelined(&mut Vec::new(), |x, y, w, h, bytes| {
                        if bytes.is_empty() {
                            framebuffer = Framebuffer::new(w, h)?;
                            Ok(())
                        } else {
                            framebuffer.apply_raw(x, y, w, h, bytes)
                        }
                    })
                    .is_ok()
                {
                    let view = (
                        (session.info.width, session.info.height),
                        writer.serve_display(),
                    );
                    if views.send(view).is_err() {
                        break;
                    }
                }
            });
            eprintln!(
                "\nServing the primary display; {} display(s) attached:",
                initial.len()
            );
            for (index, display) in initial.iter().enumerate() {
                eprintln!(
                    "  {}: {} {:?}{}",
                    index + 1,
                    display.name,
                    size(display.rect),
                    if display.primary { " (main)" } else { "" }
                );
            }
            eprintln!(
                "Within {seconds} s, change the main display or unplug or plug in a monitor.\n"
            );
            let deadline = Instant::now() + Duration::from_secs(seconds);
            let mut latest = None;
            let mut outcome = None;
            // Every layout the test itself reads, so a failure shows whether
            // Windows reported a change at all.
            let mut layout = initial.clone();
            let mut layout_changes = 0;
            while Instant::now() < deadline && outcome.is_none() {
                if let Ok(view) = seen.recv_timeout(Duration::from_millis(500)) {
                    if latest != Some(view) {
                        eprintln!("viewer shows {:?}, host announces {:?}", view.0, view.1);
                    }
                    latest = Some(view);
                }
                while let Ok(notice) = receiver.try_recv() {
                    eprintln!("host: {notice}");
                }
                let now = displays();
                if now != layout {
                    layout_changes += 1;
                    eprintln!("Windows reports a new layout:");
                    for (index, display) in now.iter().enumerate() {
                        eprintln!(
                            "  {}: {} {:?}{}",
                            index + 1,
                            display.name,
                            size(display.rect),
                            if display.primary { " (main)" } else { "" }
                        );
                    }
                    layout = now.clone();
                }
                if now != initial
                    && let (Some(view), Some((size, announced))) = (latest, expected(&now))
                    && view == (size, Some(announced))
                {
                    outcome = Some((now, view));
                }
            }
            shutdown.store(true, Ordering::Release);
            let _ = writer.shutdown();
            viewer.join().unwrap();
            host.join().unwrap().unwrap();
            let (now, view) = outcome.unwrap_or_else(|| {
                assert!(
                    layout_changes > 0,
                    "Windows reported no display change within {seconds} s; change the main \
                     display or unplug a monitor while the test runs"
                );
                let now = displays();
                assert_ne!(
                    now, initial,
                    "the layout changed {layout_changes} time(s) but was back to the original \
                     before the viewer followed; leave the change in place until PASS appears"
                );
                panic!(
                    "Windows reported {layout_changes} layout change(s), but the viewer shows \
                     {latest:?} instead of {:?}",
                    expected(&now)
                )
            });
            eprintln!(
                "\nPASS: after the change the viewer shows {:?}, display {} of {}, the main display.",
                view.0,
                view.1.unwrap().served,
                now.len()
            );
        });
    }

    /// Serve the main display on loopback while `viewer` runs with the
    /// host's address and served size.
    pub(super) fn serve_for_test(
        password: Option<&str>,
        viewer: impl FnOnce(std::net::SocketAddr, u16, u16),
    ) {
        serve_for_test_with_backend(password, CaptureBackend::Duplication, viewer);
    }

    pub(super) fn serve_for_test_with_backend(
        password: Option<&str>,
        backend: CaptureBackend,
        viewer: impl FnOnce(std::net::SocketAddr, u16, u16),
    ) {
        let shutdown = AtomicBool::new(false);
        let (notices, receiver) = std::sync::mpsc::channel();
        let notices = Mutex::new(notices);
        let report = |notice: ServerNotice| {
            if let ServerNotice::Message(message) = &notice {
                println!("host: {message}");
            }
            let _ = notices.lock().unwrap().send(notice);
        };
        let options = ServeOptions {
            tls: topvnc::transport::TlsOptions {
                unencrypted: true,
                ..Default::default()
            },
            address: "127.0.0.1:0".into(),
            allow_insecure: password.is_none(),
            ..parse_serve_arguments(&[]).unwrap()
        };
        thread::scope(|scope| {
            let host = scope.spawn(|| {
                serve_with_backend(
                    options,
                    password.map(str::to_owned),
                    &shutdown,
                    backend,
                    &report,
                )
                .map_err(|error| error.to_string())
            });
            // Also stops the host when `viewer` panics.
            let _stop = StopHost(&shutdown);
            let (address, width, height) = loop {
                if let ServerNotice::Serving {
                    address,
                    width,
                    height,
                    ..
                } = receiver.recv_timeout(Duration::from_secs(10)).unwrap()
                {
                    break (address, width, height);
                }
            };
            viewer(address, width, height);
            shutdown.store(true, Ordering::Release);
            host.join().unwrap().unwrap();
        });
    }

    struct StopHost<'a>(&'a AtomicBool);

    impl Drop for StopHost<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    /// Serves all displays on loopback, then has a viewer switch to each
    /// display and back through the protocol.
    #[test]
    #[ignore = "captures the live Windows desktop; run with --test-threads=1"]
    fn viewers_switch_between_live_displays() {
        enable_thread_dpi_awareness();
        let displays = displays();
        let all = choose_displays(DisplaySelection::All, &displays).unwrap();
        let shutdown = AtomicBool::new(false);
        let (notices, receiver) = std::sync::mpsc::channel();
        let notices = Mutex::new(notices);
        let report = |notice: ServerNotice| {
            let _ = notices.lock().unwrap().send(notice);
        };
        let options = ServeOptions {
            tls: topvnc::transport::TlsOptions {
                unencrypted: true,
                ..Default::default()
            },
            address: "127.0.0.1:0".into(),
            display: DisplaySelection::All,
            allow_insecure: true,
            ..parse_serve_arguments(&[]).unwrap()
        };
        thread::scope(|scope| {
            let host = scope.spawn(|| {
                serve(options, None, &shutdown, &report).map_err(|error| error.to_string())
            });
            let (address, width, height) = loop {
                match receiver.recv_timeout(Duration::from_secs(10)).unwrap() {
                    ServerNotice::Serving {
                        address,
                        width,
                        height,
                        ..
                    } => break (address, width, height),
                    _ => continue,
                }
            };
            assert_eq!((width, height), size(all.bounds));
            let mut session = topvnc::Session::connect_with_encoding(
                &address.to_string(),
                true,
                topvnc::Encoding::Tight { quality: 6 },
                || unreachable!(),
            )
            .unwrap();
            let writer = session.writer();
            let mut framebuffer = Framebuffer::new(width, height).unwrap();
            writer.request_update(false, width, height).unwrap();
            let mut read_until =
                |session: &mut topvnc::Session, done: &dyn Fn(&topvnc::Session) -> bool| {
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while !done(session) {
                        assert!(Instant::now() < deadline, "timed out");
                        session
                            .read_update_pipelined(&mut Vec::new(), |x, y, w, h, bytes| {
                                if bytes.is_empty() {
                                    framebuffer = Framebuffer::new(w, h)?;
                                    Ok(())
                                } else {
                                    framebuffer.apply_raw(x, y, w, h, bytes)
                                }
                            })
                            .unwrap();
                    }
                };
            let count = displays.len() as u8;
            read_until(&mut session, &|_| {
                writer.serve_display() == Some(ServedDisplays { served: 0, count })
            });
            for (index, display) in displays.iter().enumerate() {
                let number = index as u8 + 1;
                writer.request_serve_display(number).unwrap();
                let expected = size(display.rect);
                read_until(&mut session, &|session| {
                    writer.serve_display().map(|displays| displays.served) == Some(number)
                        && (session.info.width, session.info.height) == expected
                });
            }
            writer.request_serve_display(0).unwrap();
            read_until(&mut session, &|session| {
                writer.serve_display().map(|displays| displays.served) == Some(0)
                    && (session.info.width, session.info.height) == (width, height)
            });
            shutdown.store(true, Ordering::Release);
            writer.shutdown().unwrap();
            host.join().unwrap().unwrap();
        });
    }
}
