use super::super::CaptureBackend;
use super::super::tests::{serve_for_test, serve_for_test_with_backend};
use super::*;
use std::sync::mpsc;
use topvnc::{BUTTON_LEFT, HostWindow, InputWriter, ServedWindow, Session};
use windows_sys::Win32::Foundation::{LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect, PAINTSTRUCT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CB_ADDSTRING, CB_SHOWDROPDOWN, CBS_DROPDOWNLIST, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW, EndMenu, GWLP_USERDATA,
    GetClientRect, GetSystemMetrics, GetWindowLongPtrW, HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST,
    KillTimer, MF_STRING, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SW_SHOWMINNOACTIVE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageW, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TPM_NONOTIFY, TrackPopupMenu, TranslateMessage,
    WM_CHAR, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEWHEEL, WM_PAINT, WNDCLASSW,
    WS_CHILD, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
};

pub(super) const RED: u32 = 0x00ff_0000;
const GREEN: u32 = 0x0000_ff00;
pub(super) const BLUE: u32 = 0x0000_00ff;
pub(super) const PASSWORD: &str = "windows";

/// A message a test window received, with its position or key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Received {
    window: isize,
    message: u32,
    value: (i32, i32),
}

static RECEIVED: Mutex<Vec<Received>> = Mutex::new(Vec::new());

/// Fills a window with the color in its user data, as `0xrrggbb`.
unsafe extern "system" fn window_procedure(
    window: HWND,
    message: u32,
    wide: WPARAM,
    long: LPARAM,
) -> LRESULT {
    let value = match message {
        WM_LBUTTONDOWN | WM_LBUTTONUP => Some((
            i32::from(long as u16 as i16),
            i32::from((long >> 16) as u16 as i16),
        )),
        WM_CHAR => Some((wide as i32, 0)),
        WM_MOUSEWHEEL => Some((i32::from((wide >> 16) as u16 as i16), 0)),
        _ => None,
    };
    if let Some(value) = value {
        RECEIVED.lock().unwrap().push(Received {
            window: window as isize,
            message,
            value,
        });
    }
    if message == WM_CHAR && window_text(window) == "TopVNC test: answers" {
        unsafe {
            let color = GetWindowLongPtrW(window, GWLP_USERDATA) ^ (RED ^ BLUE) as isize;
            SetWindowLongPtrW(window, GWLP_USERDATA, color);
            InvalidateRect(window, std::ptr::null(), 0);
        }
    }
    match message {
        WM_ERASEBKGND => 1,
        WM_PAINT => unsafe {
            let color = GetWindowLongPtrW(window, GWLP_USERDATA) as u32;
            let mut paint = PAINTSTRUCT::default();
            let mut area = RECT::default();
            let context = BeginPaint(window, &mut paint);
            let brush = CreateSolidBrush(color.swap_bytes() >> 8);
            GetClientRect(window, &mut area);
            FillRect(context, &area, brush);
            DeleteObject(brush);
            EndPaint(window, &paint);
            0
        },
        _ => unsafe { DefWindowProcW(window, message, wide, long) },
    }
}

unsafe extern "system" fn end_menu(window: HWND, _: u32, timer: usize, _: u32) {
    unsafe {
        KillTimer(window, timer);
        EndMenu();
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

type Job = Box<dyn FnOnce() + Send>;

/// A thread that creates and runs the windows of a test. They disappear
/// with it.
pub(super) struct WindowThread(mpsc::Sender<Job>);

impl WindowThread {
    pub(super) fn start() -> Self {
        let (jobs, receiver) = mpsc::channel::<Job>();
        thread::spawn(move || {
            enable_thread_dpi_awareness();
            let class = wide("TopVNC test");
            unsafe {
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(window_procedure),
                    hInstance: GetModuleHandleW(std::ptr::null()),
                    lpszClassName: class.as_ptr(),
                    ..Default::default()
                });
            }
            let mut message = MSG::default();
            loop {
                unsafe {
                    while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                        TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
                match receiver.recv_timeout(Duration::from_millis(2)) {
                    Ok(job) => job(),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        });
        Self(jobs)
    }

    fn start_job(&self, job: impl FnOnce() + Send + 'static) {
        self.0.send(Box::new(job)).unwrap();
    }

    pub(super) fn run<R: Send + 'static>(&self, job: impl FnOnce() -> R + Send + 'static) -> R {
        let (done, result) = mpsc::channel();
        self.start_job(move || {
            let _ = done.send(job());
        });
        result.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    /// Create a window without activating it, behind all others unless it
    /// has an owner. The last argument is its x, y, width, and height,
    /// including the invisible borders.
    pub(super) fn window(
        &self,
        title: &'static str,
        color: u32,
        (style, extended): (u32, u32),
        owner: Option<WindowKey>,
        (x, y, width, height): (i32, i32, i32, i32),
    ) -> WindowKey {
        let owner = owner.map_or(0, |owner| owner.window);
        self.run(move || unsafe {
            let window = CreateWindowExW(
                extended,
                wide("TopVNC test").as_ptr(),
                wide(title).as_ptr(),
                style,
                x,
                y,
                width,
                height,
                owner as HWND,
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            );
            assert!(!window.is_null());
            SetWindowLongPtrW(window, GWLP_USERDATA, color as isize);
            let behind = if owner == 0 {
                SWP_NOACTIVATE
            } else {
                SWP_NOACTIVATE | SWP_NOZORDER
            };
            let flags = behind | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW;
            SetWindowPos(window, HWND_BOTTOM, 0, 0, 0, 0, flags);
            WindowKey::new(window).unwrap()
        })
    }

    fn show(&self, key: WindowKey, command: i32) {
        self.run(move || unsafe {
            ShowWindow(key.hwnd(), command);
        });
    }

    fn paint(&self, key: WindowKey, color: u32) {
        self.run(move || unsafe {
            SetWindowLongPtrW(key.hwnd(), GWLP_USERDATA, color as isize);
            InvalidateRect(key.hwnd(), std::ptr::null(), 0);
        });
    }

    fn place(&self, key: WindowKey, (x, y, width, height): (i32, i32, i32, i32)) {
        self.run(move || unsafe {
            SetWindowPos(
                key.hwnd(),
                std::ptr::null_mut(),
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        });
    }

    pub(super) fn close(&self, key: WindowKey) {
        self.run(move || unsafe {
            DestroyWindow(key.hwnd());
        });
    }

    /// Open a menu at the desktop point for `duration`.
    fn menu(&self, key: WindowKey, (x, y): (i32, i32), duration: Duration) {
        self.start_job(move || unsafe {
            let menu = CreatePopupMenu();
            let text = wide("A menu item");
            for id in 1..6 {
                AppendMenuW(menu, MF_STRING, id, text.as_ptr());
            }
            SetTimer(key.hwnd(), 1, duration.as_millis() as u32, Some(end_menu));
            TrackPopupMenu(menu, TPM_NONOTIFY, x, y, 0, key.hwnd(), std::ptr::null());
            DestroyMenu(menu);
        });
    }
}

/// What a capture shows, kept up to date like the serving loop does.
struct Picture {
    capture: WindowCapture,
    framebuffer: Framebuffer,
}

impl Picture {
    fn new(key: WindowKey) -> Self {
        Self {
            capture: WindowCapture::new(key).unwrap(),
            framebuffer: Framebuffer::new(1, 1).unwrap(),
        }
    }

    fn size(&self) -> (i32, i32) {
        (
            self.framebuffer.width() as i32,
            self.framebuffer.height() as i32,
        )
    }

    fn pixel(&self, x: i32, y: i32) -> u32 {
        self.framebuffer.pixels()[y as usize * self.framebuffer.width() + x as usize]
    }

    fn count(&self, color: u32) -> usize {
        let pixels = self.framebuffer.pixels();
        pixels.iter().filter(|pixel| **pixel == color).count()
    }

    /// Follow the capture until `done`. Returns how long that took.
    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) -> Duration {
        let start = Instant::now();
        while !done(self) {
            assert!(start.elapsed() < Duration::from_secs(5), "{what}");
            self.capture
                .next_frame(&mut self.framebuffer, &mut Vec::new())
                .unwrap();
        }
        start.elapsed()
    }
}

fn area_size(area: Rect) -> (i32, i32) {
    (area.right - area.left, area.bottom - area.top)
}

/// Compare the same opaque source before encoding, through each Windows API.
/// Run on the affected monitor to tell whether monitor capture through WGC
/// matches app-window capture there.
#[test]
#[ignore = "opens test windows and captures the live Windows desktop"]
fn compare_desktop_and_window_capture_colors() {
    use super::super::{attached_outputs, start_capture};
    use crate::desktop_host::{DisplayFollower, DisplaySelection};
    use windows::Win32::Graphics::Dxgi::IDXGIOutput6;

    enable_thread_dpi_awareness();
    assert!(supported(), "Windows Graphics Capture is unavailable");
    let capture = |backend| {
        start_capture(
            &mut DisplayFollower::new(DisplaySelection::Primary),
            None,
            backend,
        )
        .unwrap()
        .0
    };
    let desktop = capture(CaptureBackend::Duplication);
    let screen = desktop.area();
    let (width, height) = area_size(screen);
    let stride = width as usize;
    assert!(
        width >= 400 && height >= 128,
        "the test patches need a 400 × 128 desktop area"
    );
    let output = attached_outputs()
        .unwrap()
        .into_iter()
        .find(|output| output.area.rect == screen)
        .unwrap();
    let hdr10 = output.is_hdr10();
    if let Ok(output) = output.output.cast::<IDXGIOutput6>()
        && let Ok(mode) = unsafe { output.GetDesc1() }
    {
        println!(
            "Primary display: {} × {}, {} bits per channel, DXGI color space {:?}",
            width, height, mode.BitsPerColor, mode.ColorSpace
        );
    }
    // On an HDR10 display this exercises the same automatic choice as the
    // interactive host. On SDR we already have the default capture above.
    let monitor = capture(if hdr10 {
        CaptureBackend::Automatic
    } else {
        CaptureBackend::Graphics
    });
    assert_eq!(monitor.area(), screen);
    assert!(monitor.uses_graphics_capture);
    let windows = WindowThread::start();
    let colors = [0x10_10_10, 0x40_40_40, 0x80_80_80, 0xe0_e0_e0, 0x26_71_b8];
    let patches = colors
        .iter()
        .enumerate()
        .map(|(index, &color)| {
            let window = windows.window(
                "TopVNC color comparison",
                color,
                (WS_POPUP, 0),
                None,
                (
                    screen.left + 64 + 68 * index as i32,
                    screen.top + 64,
                    64,
                    64,
                ),
            );
            windows.run(move || unsafe {
                assert_ne!(
                    SetWindowPos(
                        window.hwnd(),
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE
                    ),
                    0
                );
            });
            let mut picture = Picture::new(window);
            picture.until("no app-window picture", |picture| {
                picture.size() == (64, 64)
            });
            let area = window.live_area().unwrap();
            (
                area.left - screen.left + 32,
                area.top - screen.top + 32,
                picture.pixel(32, 32),
            )
        })
        .collect::<Vec<_>>();

    let mut desktop_pixels = vec![0; stride * height as usize];
    let mut monitor_pixels = vec![0; desktop_pixels.len()];
    let mut changed = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(400);
    while Instant::now() < deadline {
        changed.clear();
        desktop
            .next_frame(&mut desktop_pixels, &mut changed)
            .unwrap();
        changed.clear();
        monitor
            .next_frame(&mut monitor_pixels, &mut changed)
            .unwrap();
    }

    let mut match_all = true;
    for (expected, (x, y, window)) in colors.into_iter().zip(patches) {
        let index = y as usize * stride + x as usize;
        let desktop = desktop_pixels[index];
        let monitor = monitor_pixels[index];
        println!(
            "paint #{expected:06x}, app capture #{window:06x}, monitor capture #{monitor:06x}, Desktop Duplication #{desktop:06x}"
        );
        match_all &= monitor == window && window == expected && (hdr10 || desktop == window);
    }
    assert!(match_all, "the expected capture path changed a test color");
}

#[test]
fn program_names_lose_only_their_extension() {
    for (file, name) in [
        ("notepad.exe", "notepad"),
        ("GAME.EXE", "GAME"),
        ("ไทย.exe", "ไทย"),
        ("ไทย", "ไทย"),
        (".exe", ""),
        ("exe", "exe"),
        ("", ""),
    ] {
        assert_eq!(program_name(file.into()), name);
    }
}

/// Opens small windows behind those of the desktop, without activating them.
#[test]
#[ignore = "opens windows on the live Windows desktop; run with --test-threads=1"]
fn a_window_is_captured_without_the_others() {
    enable_thread_dpi_awareness();
    let windows = WindowThread::start();
    let app = (WS_OVERLAPPEDWINDOW, 0);
    // Another app's window covers most of the one to capture.
    let cover = windows.window("TopVNC test: cover", GREEN, app, None, (80, 100, 300, 200));
    let main = windows.window("TopVNC test: main", RED, app, None, (40, 40, 420, 320));
    let tool = (WS_POPUP, WS_EX_TOOLWINDOW);
    windows.window("TopVNC test: tool", GREEN, tool, None, (60, 320, 60, 20));

    let start = Instant::now();
    let open = open_windows();
    println!("listed {} windows in {:?}", open.len(), start.elapsed());
    let position = |key| open.iter().position(|window| window.key == key);
    assert!(position(cover).unwrap() < position(main).unwrap());
    let listed = &open[position(main).unwrap()];
    assert_eq!(listed.title, "TopVNC test: main");
    assert!(listed.app.starts_with("topvnc"), "{}", listed.app);
    assert!(!listed.minimized);
    assert!(!open.iter().any(|window| window.title.ends_with("tool")));

    let area = main.live_area().unwrap();
    let start = Instant::now();
    let mut picture = Picture::new(main);
    println!("first picture after {:?}", start.elapsed());
    picture.until("no picture", |picture| picture.count(RED) > 0);
    assert_eq!(picture.size(), area_size(area));
    let client = picture.count(RED);
    // The title bar and borders are the rest.
    assert!(client > 100_000, "{client}");
    assert_eq!(picture.count(GREEN), 0);

    // New content below the covering window arrives, too.
    windows.paint(main, BLUE);
    let delay = picture.until("not painted", |picture| picture.count(BLUE) == client);
    println!("painted after {delay:?}");
    windows.paint(main, RED);
    picture.until("not painted", |picture| picture.count(RED) == client);
    assert_eq!(picture.count(GREEN), 0);

    // A pop-up the window owns is part of it, up to its edge.
    let popup_area = (area.right - 50, area.top + 100, 100, 60);
    let popup = windows.window("", BLUE, tool, Some(main), popup_area);
    picture.until("no pop-up", |picture| picture.count(BLUE) > 0);
    assert_eq!(picture.size(), area_size(area));
    assert!((2500..=3000).contains(&picture.count(BLUE)));
    assert!(main.owns(popup.hwnd()) && !main.owns(cover.hwnd()) && !popup.owns(main.hwnd()));
    windows.show(popup, SW_HIDE);
    picture.until("pop-up stays", |picture| picture.count(RED) == client);

    // A menu has no owner. It is drawn while it is open.
    let menu = (area.left + 30, area.top + 60);
    windows.menu(main, menu, Duration::from_millis(500));
    let delay = picture.until("no menu", |picture| picture.pixel(60, 90) != RED);
    println!("menu after {delay:?}");
    assert_eq!(picture.pixel(20, 90), RED);
    assert_eq!(picture.count(GREEN), 0);
    picture.until("menu stays", |picture| picture.count(RED) == client);

    // A menu of another window on the same thread is not part of it.
    windows.menu(cover, menu, Duration::from_millis(300));
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(400) {
        let damage = &mut Vec::new();
        let framebuffer = &mut picture.framebuffer;
        picture.capture.next_frame(framebuffer, damage).unwrap();
        assert_eq!(picture.count(RED), client);
    }

    // Moving keeps the picture, and the area follows.
    windows.place(main, (140, 90, 420, 320));
    let moved = main.live_area().unwrap();
    assert_eq!((moved.left, moved.top), (area.left + 100, area.top + 50));
    assert_eq!(area_size(moved), area_size(area));
    thread::sleep(Duration::from_millis(100));
    picture.until("moved", |_| true);
    assert_eq!(picture.count(RED), client);

    // Every size is followed, with its pixels.
    for size in [(500, 380), (300, 200), (640, 260)] {
        windows.place(main, (40, 40, size.0, size.1));
        let expected = area_size(main.live_area().unwrap());
        let delay = picture.until("not resized", |picture| picture.size() == expected);
        println!("resized to {expected:?} after {delay:?}");
        let (width, height) = expected;
        assert_eq!(picture.pixel(width / 2, height / 2), RED);
        assert_eq!(picture.pixel(width - 10, height - 10), RED);
        assert_eq!(picture.count(GREEN), 0);
    }

    // Minimizing keeps the last picture; restoring brings new ones.
    let size = picture.size();
    windows.show(main, SW_SHOWMINNOACTIVE);
    assert_eq!(main.state(), WindowState::Hidden);
    assert_eq!(main.live_area(), None);
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(400) {
        let framebuffer = &mut picture.framebuffer;
        let resized = picture.capture.next_frame(framebuffer, &mut Vec::new());
        assert!(!resized.unwrap());
    }
    let minimized = open_windows()
        .into_iter()
        .find(|window| window.key == main)
        .unwrap();
    assert!(minimized.minimized);
    windows.paint(main, BLUE);
    windows.show(main, SW_SHOWNOACTIVATE);
    picture.until("not restored", |picture| {
        picture.count(BLUE) > 0 && picture.count(RED) == 0
    });
    assert_eq!(main.state(), WindowState::Live);
    assert_eq!(picture.size(), size);

    windows.close(main);
    assert_eq!(main.state(), WindowState::Closed);
    assert_eq!(main.live_area(), None);
    assert!(WindowCapture::new(main).is_err());
    drop(picture);
    windows.close(cover);
}

/// Each capture ends the last thread that uses the Windows Runtime, which
/// once unloaded it and crashed one of the next captures.
#[test]
#[ignore = "opens windows on the live Windows desktop; run with --test-threads=1"]
fn captures_start_and_stop_many_times() {
    enable_thread_dpi_awareness();
    let windows = WindowThread::start();
    let app = (WS_OVERLAPPEDWINDOW, 0);
    for _ in 0..30 {
        let main = windows.window("TopVNC test: main", RED, app, None, (40, 40, 420, 320));
        let mut picture = Picture::new(main);
        picture.until("no picture", |picture| picture.count(RED) > 0);
        // A dialog with a title bar; Windows leaves those out by itself.
        let dialog = windows.window("", BLUE, app, Some(main), (100, 120, 200, 150));
        picture.until("no dialog", |picture| picture.count(BLUE) > 0);
        windows.close(dialog);
        picture.until("dialog stays", |picture| picture.count(BLUE) == 0);
        drop(picture);
        windows.close(main);
    }
}

/// Sends no input and does not change the focus.
#[test]
#[ignore = "opens windows on the live Windows desktop; run with --test-threads=1"]
fn input_is_admitted_only_where_the_window_would_get_it() {
    enable_thread_dpi_awareness();
    let windows = WindowThread::start();
    let app = (WS_OVERLAPPEDWINDOW, 0);
    let main = windows.window("TopVNC test: main", RED, app, None, (40, 40, 420, 320));
    let area = main.live_area().unwrap();
    let point = (area.left + 200, area.top + 150);
    let outside = (area.left - 20, area.top + 150);
    let front = |key: WindowKey| {
        windows.run(move || unsafe {
            let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;
            SetWindowPos(key.hwnd(), HWND_TOPMOST, 0, 0, 0, 0, flags);
        });
    };
    front(main);
    assert!(main.is_at(point));
    assert!(!main.is_at(outside));
    // Visible, but another app has the focus.
    assert!(!main.is_in_front());

    // A dialog of the window takes its input; the window does not take the
    // dialog's.
    let dialog = windows.window(
        "TopVNC test: dialog",
        BLUE,
        app,
        Some(main),
        (140, 120, 200, 150),
    );
    front(dialog);
    assert!(main.is_at(point) && dialog.is_at(point));
    assert!(!dialog.is_at((area.left + 10, area.top + 60)));
    windows.close(dialog);

    // So does its menu, but not one of another window.
    let cover = windows.window("TopVNC test: cover", GREEN, app, None, (600, 40, 300, 200));
    for (owner, own) in [(main, true), (cover, false)] {
        windows.menu(
            owner,
            (point.0 - 10, point.1 - 10),
            Duration::from_millis(400),
        );
        thread::sleep(Duration::from_millis(200));
        let menu = unsafe {
            WindowFromPoint(POINT {
                x: point.0,
                y: point.1,
            })
        };
        assert_eq!(class_name(menu), MENU_CLASS);
        assert_eq!(main.is_at(point), own);
        assert_eq!(cover.is_at(point), !own);
        thread::sleep(Duration::from_millis(300));
    }

    // Covered by another app's window.
    windows.place(cover, (60, 60, 300, 250));
    front(cover);
    assert!(!main.is_at(point) && cover.is_at(point));
    windows.close(cover);
    assert!(main.is_at(point));
    windows.close(main);
    assert!(!main.is_at(point) && !main.is_in_front());
}

/// How long nobody used this computer's keyboard and mouse.
pub(super) fn idle_time() -> Duration {
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    let now = unsafe {
        GetLastInputInfo(&mut info);
        GetTickCount()
    };
    Duration::from_millis(u64::from(now.wrapping_sub(info.dwTime)))
}

/// Wait until nobody used this computer for `seconds`, or for the number of
/// seconds in `TOPVNC_TEST_IDLE_SECONDS`.
pub(super) fn wait_until_idle(seconds: u64) {
    let quiet = std::env::var("TOPVNC_TEST_IDLE_SECONDS")
        .ok()
        .and_then(|seconds| seconds.parse().ok())
        .unwrap_or(seconds);
    let start = Instant::now();
    while idle_time() < Duration::from_secs(quiet) {
        assert!(
            start.elapsed() < Duration::from_secs(4 * 3600),
            "this computer is in use; the test did not run"
        );
        thread::sleep(Duration::from_millis(500));
    }
}

/// The color a test window is filled with.
pub(super) fn color(key: WindowKey) -> u32 {
    unsafe { GetWindowLongPtrW(key.hwnd(), GWLP_USERDATA) as u32 }
}

/// A viewer connected to a live host.
pub(super) struct Viewer {
    pub(super) session: Session,
    pub(super) writer: InputWriter,
    pub(super) framebuffer: Framebuffer,
}

impl Viewer {
    fn connect(
        address: std::net::SocketAddr,
        encoding: topvnc::Encoding,
        size: (u16, u16),
    ) -> Self {
        // The host then answers requests within 50 ms even when nothing
        // changes; pushed updates would wait for the next change.
        Self::connect_with(address, encoding, size, false)
    }

    pub(super) fn connect_with(
        address: std::net::SocketAddr,
        encoding: topvnc::Encoding,
        (width, height): (u16, u16),
        push: bool,
    ) -> Self {
        let mut session =
            Session::connect_with_encoding(&address.to_string(), false, encoding, || {
                Ok(PASSWORD.into())
            })
            .unwrap();
        session.set_continuous_updates(push);
        let mut viewer = Self {
            writer: session.writer(),
            session,
            framebuffer: Framebuffer::new(width, height).unwrap(),
        };
        viewer.writer.request_update(false, width, height).unwrap();
        viewer.until("windows are not offered", |viewer| {
            viewer.writer.offers_windows()
        });
        viewer
    }

    pub(super) fn size(&self) -> (i32, i32) {
        (
            self.framebuffer.width() as i32,
            self.framebuffer.height() as i32,
        )
    }

    /// Choose a window and wait for its picture.
    pub(super) fn choose(&mut self, id: u32, key: WindowKey) {
        self.writer.request_serve_window(id).unwrap();
        self.until_state(id, WindowState::Live);
        self.until("not the window's size", |viewer| {
            Some(viewer.size()) == key.live_area().map(area_size)
        });
    }

    /// Read updates for a while; `check` must always hold.
    fn watch(&mut self, duration: Duration, check: impl Fn(&Self) -> bool) {
        let start = Instant::now();
        self.until("check failed", |viewer| {
            assert!(check(viewer));
            start.elapsed() >= duration
        });
    }

    /// Read one update.
    pub(super) fn read(&mut self) {
        let framebuffer = &mut self.framebuffer;
        self.session
            .read_update_pipelined(&mut Vec::new(), |x, y, width, height, bytes| {
                if bytes.is_empty() {
                    *framebuffer = Framebuffer::new(width, height)?;
                    Ok(())
                } else {
                    framebuffer.apply_raw(x, y, width, height, bytes)
                }
            })
            .unwrap();
    }

    pub(super) fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(self) {
            assert!(Instant::now() < deadline, "{what}");
            self.read();
        }
    }

    fn count(&self, color: u32) -> usize {
        let pixels = self.framebuffer.pixels();
        pixels
            .iter()
            .filter(|pixel| **pixel & 0x00ff_ffff == color)
            .count()
    }

    /// The host's window with this title, from a list asked for now.
    pub(super) fn find(&mut self, title: &str) -> HostWindow {
        self.writer.request_window_list().unwrap();
        // The host lists its windows at most every 250 ms.
        self.watch(Duration::from_millis(600), |_| true);
        let windows = self.writer.host_windows();
        windows
            .iter()
            .find(|window| window.title == title)
            .unwrap_or_else(|| panic!("{title} is not among {} windows", windows.len()))
            .clone()
    }

    fn until_state(&mut self, id: u32, state: WindowState) {
        self.until(&format!("not {state:?}"), |viewer| {
            viewer.writer.serve_window() == Some(ServedWindow { id, state })
        });
    }

    fn click(&self, x: u16, y: u16) {
        self.writer.pointer(0, x, y).unwrap();
        self.writer.pointer(BUTTON_LEFT, x, y).unwrap();
        self.writer.pointer(0, x, y).unwrap();
    }
}

/// Covers the whole desktop with a window of this test, so that input that
/// goes astray reaches neither the user's apps nor their data.
pub(super) fn shield(windows: &WindowThread) -> WindowKey {
    let (x, y, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let tool = (WS_POPUP, WS_EX_TOOLWINDOW);
    let shield = windows.window("", 0x0030_3030, tool, None, (x, y, width, height));
    raise(windows, shield);
    for step in 1..10 {
        let point = (x + width * step / 10, y + height * step / 10);
        assert!(
            shield.is_at(point),
            "another window is in front at {point:?}"
        );
    }
    shield
}

/// Put a window in front, with the keyboard focus. Panics before any input
/// is sent if Windows does not allow it.
pub(super) fn raise(windows: &WindowThread, key: WindowKey) {
    windows.run(move || unsafe {
        let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;
        // To the top of the windows that do not always stay there.
        SetWindowPos(key.hwnd(), HWND_TOPMOST, 0, 0, 0, 0, flags);
        SetWindowPos(key.hwnd(), HWND_NOTOPMOST, 0, 0, 0, 0, flags);
    });
    assert!(
        key.bring_to_front(|| true),
        "Windows keeps another window in front"
    );
}

/// A viewer lists the host's windows, chooses one, and follows it until it
/// closes. Sends no input and does not change the focus.
#[test]
#[ignore = "opens windows on the live Windows desktop; run with --test-threads=1"]
fn viewers_see_only_the_window_they_choose() {
    check_window_switching(CaptureBackend::Duplication);
}

#[test]
#[ignore = "opens windows on the live Windows desktop; run with --test-threads=1"]
fn graphics_capture_viewers_switch_between_desktop_and_window() {
    check_window_switching(CaptureBackend::Graphics);
}

fn check_window_switching(backend: CaptureBackend) {
    enable_thread_dpi_awareness();
    LEAVE_FOCUS.store(true, Ordering::Release);
    let windows = WindowThread::start();
    let app = (WS_OVERLAPPEDWINDOW, 0);
    let cover = windows.window("TopVNC test: cover", GREEN, app, None, (90, 90, 560, 440));
    let main = windows.window("TopVNC test: main", RED, app, None, (100, 100, 500, 400));
    serve_for_test_with_backend(Some(PASSWORD), backend, |address, width, height| {
        let display = (i32::from(width), i32::from(height));
        let mut viewer = Viewer::connect(address, topvnc::Encoding::Zlib, (width, height));
        let listed = viewer.find("TopVNC test: main");
        let other = viewer.find("TopVNC test: cover");
        assert!(!listed.minimized && !listed.capture_failed && listed.id != other.id);

        // Numbers that were never listed are ignored.
        viewer.writer.request_serve_window(9999).unwrap();
        viewer.watch(Duration::from_millis(300), |viewer| {
            viewer.writer.serve_window().is_none()
        });

        viewer.choose(listed.id, main);
        viewer.until("not the window", |viewer| viewer.count(RED) > 100_000);
        assert_eq!(viewer.count(GREEN), 0);
        windows.paint(main, BLUE);
        viewer.until("not painted", |viewer| viewer.count(BLUE) > 100_000);
        windows.paint(main, RED);
        viewer.until("not painted", |viewer| viewer.count(RED) > 100_000);

        windows.place(main, (160, 120, 620, 300));
        let resized = area_size(main.live_area().unwrap());
        viewer.until("not resized", |viewer| viewer.size() == resized);
        viewer.until("no picture", |viewer| viewer.count(RED) > 100_000);
        assert_eq!(viewer.count(GREEN), 0);

        // Another window, and back.
        viewer.choose(other.id, cover);
        viewer.until("not the other", |viewer| {
            viewer.count(GREEN) > 100_000 && viewer.count(RED) == 0
        });
        viewer.choose(listed.id, main);
        viewer.until("not the first", |viewer| {
            viewer.count(RED) > 100_000 && viewer.count(GREEN) == 0
        });

        // Minimized: the last picture stays, and so does the choice.
        windows.show(main, SW_SHOWMINNOACTIVE);
        viewer.until_state(listed.id, WindowState::Hidden);
        viewer.until("older viewers are not told", |viewer| {
            viewer.writer.capture_status() == topvnc::CaptureStatus::Unavailable
        });
        viewer.watch(Duration::from_millis(500), |viewer| {
            viewer.size() == resized && viewer.count(GREEN) == 0
        });
        assert!(viewer.find("TopVNC test: main").minimized);
        viewer.choose(listed.id, main);
        viewer.until("not live again", |viewer| {
            viewer.writer.capture_status() == topvnc::CaptureStatus::Live
        });

        // Closed: nothing else is shown until the viewer asks.
        windows.close(main);
        viewer.until_state(listed.id, WindowState::Closed);
        viewer.watch(Duration::from_secs(1), |viewer| {
            viewer.size() == resized
                && viewer.count(GREEN) == 0
                && viewer.writer.serve_window().is_some()
        });
        viewer.writer.request_serve_window(listed.id).unwrap();
        viewer.watch(Duration::from_millis(300), |viewer| {
            viewer.size() == resized
        });
        // The display it served before is a choice like any other.
        let displays = viewer.writer.serve_display().unwrap();
        viewer
            .writer
            .request_serve_display(displays.served)
            .unwrap();
        viewer.until("no display", |viewer| {
            viewer.writer.serve_window().is_none()
                && viewer.size() == display
                && viewer.writer.capture_status() == topvnc::CaptureStatus::Live
        });
        viewer.writer.shutdown().unwrap();
    });
    windows.close(cover);
    LEAVE_FOCUS.store(false, Ordering::Release);
}

/// Whether a picture's pixel is clearly `color`, one of the test colors,
/// after JPEG compression.
fn looks(pixel: u32, color: u32) -> bool {
    let channels = |value: u32| value.to_be_bytes()[1..].to_vec();
    channels(pixel)
        .into_iter()
        .zip(channels(color))
        .all(|(seen, sent)| seen.abs_diff(sent) < 60)
}

/// A camera pictures a window that others cover, and nothing while it is
/// minimized. Sends no input and does not change the focus.
#[test]
#[ignore = "opens windows on the live Windows desktop; run with --test-threads=1"]
fn the_camera_pictures_one_window_without_the_others() {
    enable_thread_dpi_awareness();
    let windows = WindowThread::start();
    let app = (WS_OVERLAPPEDWINDOW, 0);
    // Each goes behind all others, so the cover is in front of the main one.
    let cover = windows.window("TopVNC test: cover", GREEN, app, None, (90, 90, 560, 440));
    let main = windows.window("TopVNC test: main", RED, app, None, (100, 100, 500, 400));
    let mut camera = WindowCamera::default();
    for round in 0..20 {
        let start = Instant::now();
        let (pixels, size) = camera.picture(main).unwrap().expect("no picture");
        if round < 2 {
            eprintln!("picture {round}: {:?}", start.elapsed());
        }
        let area = area_size(main.live_area().unwrap());
        assert_eq!((i32::from(size.0), i32::from(size.1)), area);
        let red = pixels.iter().filter(|pixel| **pixel == RED).count();
        assert!(red > pixels.len() * 3 / 4, "{red} of {}", pixels.len());
        assert!(!pixels.contains(&GREEN));
        let start = Instant::now();
        let ((width, height), jpeg) = crate::app_windows::preview_jpeg(&pixels, size).unwrap();
        if round < 2 {
            eprintln!(
                "JPEG {width}x{height}, {} bytes: {:?}",
                jpeg.len(),
                start.elapsed()
            );
        }
    }
    windows.show(main, SW_SHOWMINNOACTIVE);
    let deadline = Instant::now() + Duration::from_secs(2);
    while main.state() != WindowState::Hidden {
        assert!(Instant::now() < deadline, "not minimized");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(camera.picture(main).unwrap().is_none());
    windows.close(main);
    assert!(camera.picture(main).unwrap().is_none());
    windows.close(cover);
}

/// A viewer gets pictures of the windows it asks for, from the host's
/// picture thread. Sends no input and does not change the focus.
#[test]
#[ignore = "opens windows on the live Windows desktop; run with --test-threads=1"]
fn viewers_get_pictures_of_the_windows_they_ask_for() {
    enable_thread_dpi_awareness();
    let windows = WindowThread::start();
    let app = (WS_OVERLAPPEDWINDOW, 0);
    // Each goes behind all others, so the cover is in front of the main one.
    let cover = windows.window("TopVNC test: cover", GREEN, app, None, (90, 90, 560, 440));
    let main = windows.window("TopVNC test: main", RED, app, None, (100, 100, 500, 400));
    serve_for_test(Some(PASSWORD), |address, width, height| {
        let mut viewer = Viewer::connect(address, topvnc::Encoding::Zlib, (width, height));
        viewer.until("pictures are not offered", |viewer| {
            viewer.writer.offers_window_previews()
        });
        let listed = viewer.find("TopVNC test: main");
        let picture = |viewer: &mut Viewer| {
            let start = Instant::now();
            let before = viewer.writer.window_previews();
            viewer.writer.request_window_preview(listed.id).unwrap();
            viewer.until("no picture", |viewer| {
                viewer.writer.window_previews().iter().any(|(id, preview)| {
                    *id == listed.id
                        && !before
                            .iter()
                            .any(|(_, old)| std::sync::Arc::ptr_eq(old, preview))
                })
            });
            eprintln!("picture after {:?}", start.elapsed());
            let previews = viewer.writer.window_previews();
            let (_, preview) = previews.iter().find(|(id, _)| *id == listed.id).unwrap();
            (**preview).clone()
        };
        let preview = picture(&mut viewer);
        let area = area_size(main.live_area().unwrap());
        assert!(preview.width <= topvnc::MAX_WINDOW_PREVIEW_WIDTH);
        assert!(preview.height <= topvnc::MAX_WINDOW_PREVIEW_HEIGHT);
        // The window's shape, give or take a pixel.
        let shape = |width: i32, height: i32| width * 1000 / height;
        let (seen, sent) = (
            shape(preview.width.into(), preview.height.into()),
            shape(area.0, area.1),
        );
        assert!(seen.abs_diff(sent) < 20, "{seen} {sent}");
        let red = preview
            .pixels
            .iter()
            .filter(|pixel| looks(**pixel, RED))
            .count();
        assert!(red > preview.pixels.len() * 3 / 4);
        assert!(!preview.pixels.iter().any(|pixel| looks(*pixel, GREEN)));
        // Nothing to picture while minimized.
        windows.show(main, SW_SHOWMINNOACTIVE);
        assert!(viewer.find("TopVNC test: main").minimized);
        assert!(picture(&mut viewer).is_empty());
        windows.close(main);
        assert!(picture(&mut viewer).is_empty());
        viewer.writer.shutdown().unwrap();
    });
    windows.close(cover);
}

/// TopVNC's own window is listed too, and its thread may be waiting for the
/// host to stop.
#[test]
fn titles_are_read_without_waiting_for_the_window() {
    let (created, window) = std::sync::mpsc::channel();
    let (finish, finished) = std::sync::mpsc::channel::<()>();
    let owner = thread::spawn(move || {
        let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<_>>();
        // Never shown, and this thread never handles its messages.
        let window = unsafe {
            CreateWindowExW(
                0,
                wide("STATIC").as_ptr(),
                wide("TopVNC test: busy").as_ptr(),
                0,
                0,
                0,
                10,
                10,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        created.send(window as isize).unwrap();
        let _ = finished.recv();
        unsafe { DestroyWindow(window) };
    });
    let window = window.recv().unwrap();
    assert_ne!(window, 0);
    let (sender, title) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || sender.send(window_text(window as HWND)));
    let title = title.recv_timeout(Duration::from_secs(5));
    drop(finish);
    owner.join().unwrap();
    let _ = reader.join();
    assert_eq!(title.as_deref(), Ok("TopVNC test: busy"));
}

fn wait_for(what: &str, done: impl Fn(&[Received]) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !done(&RECEIVED.lock().unwrap()) {
        assert!(
            Instant::now() < deadline,
            "{what}: {:?}",
            RECEIVED.lock().unwrap()
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// A viewer chooses a window that is covered by another app's window, sees
/// only that one, and controls it. Covers the desktop, takes the keyboard
/// focus, and moves the pointer for a few seconds.
#[test]
#[ignore = "takes the keyboard focus and the pointer of the live Windows desktop"]
fn viewers_choose_and_control_one_window() {
    enable_thread_dpi_awareness();
    wait_until_idle(300);
    let user_window = unsafe { GetForegroundWindow() } as isize;
    let user_pointer = super::super::cursor_position();

    let windows = WindowThread::start();
    let shield = shield(&windows);
    let app = (WS_OVERLAPPEDWINDOW, 0);
    let main = windows.window("TopVNC test: main", RED, app, None, (100, 100, 500, 400));
    raise(&windows, main);
    let cover = windows.window("TopVNC test: cover", GREEN, app, None, (90, 90, 560, 440));
    raise(&windows, cover);
    RECEIVED.lock().unwrap().clear();

    serve_for_test(Some(PASSWORD), |address, width, height| {
        let mut viewer = Viewer::connect(address, topvnc::Encoding::Zlib, (width, height));
        let listed = viewer.find("TopVNC test: main");
        assert!(!listed.minimized && !listed.capture_failed);

        // Choosing the window shows only it, at its own size.
        viewer.writer.request_serve_window(listed.id).unwrap();
        viewer.until_state(listed.id, WindowState::Live);
        let size = area_size(main.live_area().unwrap());
        viewer.until("not the window", |viewer| {
            (
                viewer.session.info.width.into(),
                viewer.session.info.height.into(),
            ) == size
                && viewer.count(RED) > 100_000
        });
        assert_eq!(viewer.count(GREEN), 0);

        let received = |message, value: (i32, i32)| Received {
            window: main.window,
            message,
            value,
        };
        // The client area starts below the title bar.
        let mut origin = POINT::default();
        unsafe { windows_sys::Win32::Graphics::Gdi::ClientToScreen(main.hwnd(), &mut origin) };
        let area = main.live_area().unwrap();
        let client = (origin.x - area.left, origin.y - area.top);
        let at = |x: i32, y: i32| ((x + client.0) as u16, (y + client.1) as u16);

        // Clicks and keys reach it although another window is in front.
        for round in 0..3 {
            RECEIVED.lock().unwrap().clear();
            let round_point = (50 + round, 60 + round);
            raise(&windows, cover);
            let (x, y) = at(round_point.0, round_point.1);
            viewer.click(x, y);
            wait_for("no click", |all| {
                all.contains(&received(WM_LBUTTONDOWN, round_point))
                    && all.contains(&received(WM_LBUTTONUP, round_point))
            });
            raise(&windows, cover);
            viewer.writer.key(u32::from(b'a'), true).unwrap();
            viewer.writer.key(u32::from(b'a'), false).unwrap();
            wait_for("no key", |all| {
                all.contains(&received(WM_CHAR, (i32::from(b'a'), 0)))
            });
            let all = RECEIVED.lock().unwrap().clone();
            assert!(all.iter().all(|item| item.window == main.window), "{all:?}");
        }

        // Moved and resized by its own app, the same pixel is still hit.
        windows.place(main, (220, 160, 560, 420));
        let size = area_size(main.live_area().unwrap());
        viewer.until("not resized", |viewer| {
            (
                viewer.session.info.width.into(),
                viewer.session.info.height.into(),
            ) == size
        });
        RECEIVED.lock().unwrap().clear();
        let (x, y) = at(200, 150);
        viewer.click(x, y);
        wait_for("no click after moving", |all| {
            all.contains(&received(WM_LBUTTONDOWN, (200, 150)))
        });

        // Dragging the title bar moves the window by the pointer's distance.
        let before = main.live_area().unwrap();
        viewer.writer.pointer(0, 200, 12).unwrap();
        viewer.writer.pointer(BUTTON_LEFT, 200, 12).unwrap();
        thread::sleep(Duration::from_millis(100));
        for step in 1..=20u16 {
            let position = (200 + step * 2, 12 + step);
            viewer
                .writer
                .pointer(BUTTON_LEFT, position.0, position.1)
                .unwrap();
            thread::sleep(Duration::from_millis(10));
        }
        viewer.writer.pointer(0, 240, 32).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let after = main.live_area().unwrap();
            let moved = (after.left - before.left, after.top - before.top);
            if moved == (40, 20) {
                break;
            }
            assert!(Instant::now() < deadline, "moved by {moved:?}");
            thread::sleep(Duration::from_millis(10));
        }

        // The list of a drop-down box is drawn over the window.
        let combo = windows.run(move || unsafe {
            let combo = CreateWindowExW(
                0,
                wide("COMBOBOX").as_ptr(),
                std::ptr::null(),
                WS_CHILD | WS_VISIBLE | CBS_DROPDOWNLIST as u32,
                20,
                20,
                200,
                200,
                main.hwnd(),
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            );
            let text = wide("An entry");
            for _ in 0..5 {
                SendMessageW(combo, CB_ADDSTRING, 0, text.as_ptr() as LPARAM);
            }
            combo as isize
        });
        // Below the closed box, inside its list.
        let inside = at(60, 80);
        let pixel = |viewer: &Viewer| {
            viewer.framebuffer.pixels()
                [usize::from(inside.1) * viewer.framebuffer.width() + usize::from(inside.0)]
                & 0x00ff_ffff
        };
        viewer.until("no plain window", |viewer| pixel(viewer) == RED);
        windows.run(move || unsafe {
            SendMessageW(combo as HWND, CB_SHOWDROPDOWN, 1, 0);
        });
        viewer.until("no list", |viewer| pixel(viewer) != RED);
        windows.run(move || unsafe {
            SendMessageW(combo as HWND, CB_SHOWDROPDOWN, 0, 0);
            DestroyWindow(combo as HWND);
        });
        viewer.until("list stays", |viewer| pixel(viewer) == RED);

        // A window that stays on top keeps its clicks; viewers are told.
        windows.run(move || unsafe {
            SetWindowPos(
                cover.hwnd(),
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
            );
        });
        RECEIVED.lock().unwrap().clear();
        let (x, y) = at(30, 40);
        viewer.click(x, y);
        viewer.until("refusal is not announced", |viewer| {
            viewer.writer.input_status() != topvnc::InputStatus::Accepted
        });
        assert_eq!(*RECEIVED.lock().unwrap(), []);
        windows.show(cover, SW_HIDE);
        viewer.click(x, y);
        wait_for("no click after uncovering", |all| {
            all.contains(&received(WM_LBUTTONDOWN, (30, 40)))
        });
        viewer.until("input is still refused", |viewer| {
            viewer.writer.input_status() == topvnc::InputStatus::Accepted
        });

        // Minimized: viewers are told, keep the picture, and send nothing.
        windows.show(main, SW_SHOWMINNOACTIVE);
        viewer.until_state(listed.id, WindowState::Hidden);
        RECEIVED.lock().unwrap().clear();
        viewer.click(x, y);
        thread::sleep(Duration::from_millis(200));
        assert_eq!(*RECEIVED.lock().unwrap(), []);
        assert_eq!(viewer.count(GREEN), 0);
        // Choosing it again restores it.
        viewer.writer.request_serve_window(listed.id).unwrap();
        viewer.until_state(listed.id, WindowState::Live);

        // Closed: viewers are told, and the desktop does not appear.
        windows.close(main);
        viewer.until_state(listed.id, WindowState::Closed);
        let closed_size = (viewer.session.info.width, viewer.session.info.height);
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(1) {
            thread::sleep(Duration::from_millis(50));
            assert_eq!(
                (viewer.session.info.width, viewer.session.info.height),
                closed_size
            );
        }
        viewer.until_state(listed.id, WindowState::Closed);

        // Only the viewer's choice brings the display back.
        viewer.writer.request_serve_display(1).unwrap();
        viewer.until("no display", |viewer| {
            viewer.writer.serve_window().is_none()
                && (viewer.session.info.width, viewer.session.info.height) != closed_size
        });
        viewer.writer.shutdown().unwrap();
    });
    windows.close(cover);
    windows.close(shield);
    unsafe {
        SetForegroundWindow(user_window as HWND);
        if let Some((x, y)) = user_pointer {
            windows_sys::Win32::UI::WindowsAndMessaging::SetCursorPos(x, y);
        }
    }
}
